//! Level 2 signed per-test execution journal, 5-runner exact resume filter
//! builders within `repeat::Limits::of_host`, deterministic JUnit merger
//! orchestration, and ADR 0064 `FAIL -> PASS` flake audit (`resume-audit.tsv`)
//! + Level 1 promotion blocking (spec `#4371` / `#4375`).
//!
//! Storage layout under `<records>` (outside every worktree):
//! - Signed journal: `<records>/journals/<host_tag>/<head>/<step>--<subblock_slug>.tsv`
//!   signed per line under HMAC-SHA256 domain
//!   `journal-v1:<head>--<host_tag>:<step>:<subblock_id>`.
//! - Immutable attempt fragments: `<records>/journals/<host_tag>/<head>/<step>--<subblock_slug>/`
//!   holding `attempt-<n>.xml` and optional `attempt-<n>.insta-refs.txt`,
//!   `attempt-<n>.test-records/`, and `attempt-<n>.docs-samples-counts/`.
//! - Signed ADR 0064 audit ledger: `<records>/resume-audit.tsv` signed per line
//!   under HMAC-SHA256 domain `resume-audit-v1`.
//!
//! Size: single cohesive concern — Level 2 per-test signed journal lifecycle,
//! exact 5-runner resume filter synthesis, attempt JUnit merge verification,
//! and ADR 0064 `FAIL -> PASS` audit/L1-promotion gating.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Phase B MR5/MR6 wires JournalStore, filter builders, and L1 promotion checks into dag_exec and t3-run (#4371)"
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::plan::{is_valid_commit_sha, past_max_age};
use super::runs::{Key, host_tag, is_valid_host_tag, signed_line};
use super::store_fs::{
    atomic_write_file, collect_regular_files_checked, copy_dir_files, copy_dir_files_under,
    current_unix_secs, ensure_real_dir_under, ensure_real_file_under, validate_step,
};
use super::subblock_key::{ContentKey, SubblockId};
use crate::environment::Environment;
use crate::junit::{
    self, AttemptJunit, Ending, MergedJunit,
    manifest::{EvidenceManifest, MANIFEST_FILE, MANIFEST_SCHEMA_VERSION, RunnerEvidence},
};
use crate::output;
use crate::quarantine;
use crate::repeat::{Limits, footprint};
use crate::runners::{self, Runner, TestId};

/// Subdirectory inside `<records>` storing Level 2 per-test journals and
/// immutable per-attempt JUnit/side-fragment files.
pub(crate) const JOURNALS_DIR: &str = "journals";

/// Shared ADR 0064 signed `FAIL -> PASS` audit ledger inside `<records>`.
pub(crate) const RESUME_AUDIT_FILE: &str = "resume-audit.tsv";

/// HMAC-SHA256 signing domain for `resume-audit.tsv` lines.
pub(crate) const RESUME_AUDIT_DOMAIN: &str = "resume-audit-v1";

const RESUME_AUDIT_KIND: &str = "resume_fail_to_pass";
const HEADER_KIND: &str = "header";
const ATTEMPT_KIND: &str = "attempt";
const TEST_KIND: &str = "test";
const NONE_MARKER: &str = "-";
/// Vitest flag enabling faster pre-parsing on filtered resume invocations
/// (supported natively by workspace `vitest 5.0.5`).
const VITEST_PRE_PARSE_FLAG: &str = "--experimental.preParse";
/// Byte length of `runners::vitest_pattern` wrapper `"^(?:"` + `")$"`.
const VITEST_PATTERN_WRAPPER_LEN: usize = 6;
/// Byte length of `runners::playwright_pattern` wrapper `"(?:^| )(?:"` + `")(?: |$)"`.
const PLAYWRIGHT_PATTERN_WRAPPER_LEN: usize = 17;

/// Supported test runners for Level 2 per-test journaling and exact resume
/// filter generation.
#[derive(
    clap::ValueEnum,
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[value(rename_all = "lowercase")]
pub(crate) enum JournalRunner {
    Nextest,
    Vitest,
    Playwright,
    Pytest,
    Rustdoc,
}

impl JournalRunner {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Nextest => "nextest",
            Self::Vitest => "vitest",
            Self::Playwright => "playwright",
            Self::Pytest => "pytest",
            Self::Rustdoc => "rustdoc",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "nextest" => Ok(Self::Nextest),
            "vitest" => Ok(Self::Vitest),
            "playwright" => Ok(Self::Playwright),
            "pytest" => Ok(Self::Pytest),
            "rustdoc" => Ok(Self::Rustdoc),
            other => bail!(
                "unknown journal runner {other:?}: expected nextest, vitest, playwright, pytest, or rustdoc"
            ),
        }
    }

    pub(crate) const fn to_suite_runner(self) -> Option<Runner> {
        match self {
            Self::Nextest => Some(Runner::Nextest),
            Self::Vitest => Some(Runner::Vitest),
            Self::Playwright => Some(Runner::Playwright),
            Self::Pytest => Some(Runner::Pytest),
            Self::Rustdoc => None,
        }
    }
}

impl From<Runner> for JournalRunner {
    fn from(runner: Runner) -> Self {
        match runner {
            Runner::Nextest => Self::Nextest,
            Runner::Vitest => Self::Vitest,
            Runner::Playwright => Self::Playwright,
            Runner::Pytest => Self::Pytest,
        }
    }
}

impl fmt::Display for JournalRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Signed per-test outcome recorded in a Level 2 journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TestOutcome {
    Pass,
    Fail,
    Skip,
}

impl TestOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "pass" => Ok(Self::Pass),
            "fail" => Ok(Self::Fail),
            "skip" => Ok(Self::Skip),
            other => bail!("invalid journal test outcome {other:?}: expected pass, fail, or skip"),
        }
    }
}

impl From<Ending> for TestOutcome {
    fn from(ending: Ending) -> Self {
        match ending {
            Ending::Passed => Self::Pass,
            Ending::Failed => Self::Fail,
            Ending::Skipped => Self::Skip,
        }
    }
}

/// Validated identity coordinates of one Level 2 sub-block journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JournalKey {
    pub(crate) head: String,
    pub(crate) host: String,
    pub(crate) host_tag: String,
    pub(crate) step: String,
    pub(crate) subblock_id: SubblockId,
}

impl JournalKey {
    /// Validates and constructs a [`JournalKey`].
    pub(crate) fn new(head: &str, host: &str, step: &str, subblock_id: SubblockId) -> Result<Self> {
        ensure!(
            is_valid_commit_sha(head),
            "invalid journal head commit SHA {head:?}"
        );
        validate_field("host", host)?;
        validate_step(step)?;
        let tag = host_tag(host);
        ensure!(
            is_valid_host_tag(&tag),
            "derived invalid host tag {tag:?} from host {host:?}"
        );
        Ok(Self {
            head: head.to_owned(),
            host: host.to_owned(),
            host_tag: tag,
            step: step.to_owned(),
            subblock_id,
        })
    }

    /// Exact HMAC-SHA256 signing domain binding every journal line to
    /// `(head, host_tag, step, subblock_id)`:
    /// `journal-v1:<head>--<host_tag>:<step>:<subblock_id>`.
    pub(crate) fn signing_domain(&self) -> String {
        format!(
            "journal-v1:{}--{}:{}:{}",
            self.head, self.host_tag, self.step, self.subblock_id
        )
    }

    /// Deterministic filesystem stem `<step>--<subblock_slug>`.
    pub(crate) fn file_stem(&self) -> String {
        format!("{}--{}", self.step, self.subblock_id.slug())
    }
}

/// Signed header line at line 1 of a Level 2 journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JournalHeader {
    pub(crate) content_key: ContentKey,
    pub(crate) host: String,
    pub(crate) tree: String,
    pub(crate) order_seed: Option<String>,
    pub(crate) created_at: u64,
}

/// Verified reference to an immutable attempt JUnit XML file stored inside the
/// journal's attempt directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttemptJunitRef {
    /// Relative filename inside `<step>--<subblock_slug>/` (e.g. `attempt-1.xml`).
    pub(crate) rel_path: String,
    /// Lowercase 64-hex SHA-256 of the immutable XML file.
    pub(crate) sha256: ContentKey,
}

/// Signed attempt line in a Level 2 journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttemptRecord {
    pub(crate) attempt_n: u32,
    pub(crate) exit_status: i32,
    pub(crate) interrupted: bool,
    pub(crate) junit: Option<AttemptJunitRef>,
    pub(crate) at: u64,
}

/// Signed per-test outcome line in a Level 2 journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestRecord {
    pub(crate) attempt_n: u32,
    pub(crate) runner: JournalRunner,
    pub(crate) test_id: String,
    pub(crate) outcome: TestOutcome,
    pub(crate) duration_ms: u64,
    pub(crate) at: u64,
}

/// Verified Level 2 execution journal parsed from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Journal {
    pub(crate) header: JournalHeader,
    pub(crate) attempts: Vec<AttemptRecord>,
    pub(crate) tests: Vec<TestRecord>,
}

/// One `FAIL -> PASS` transition observed across attempts on the same
/// `content_key` (ADR 0064).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FailToPassTransition {
    pub(crate) runner: JournalRunner,
    pub(crate) test_id: String,
    pub(crate) prev_attempt: u32,
    pub(crate) curr_attempt: u32,
}

/// Decision returned by [`l1_promotion_decision`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum L1PromotionDecision {
    /// Clean pass or pure `UNRUN`-resumed pass with zero `FAIL -> PASS`
    /// transitions and zero remaining failing tests: eligible for L1 cache.
    Allowed,
    /// One or more tests transitioned `FAIL -> PASS` across resumed attempts:
    /// ADR 0064 forbids promoting this sub-block into cross-commit L1 cache.
    BlockedFailToPass {
        transitions: Vec<FailToPassTransition>,
    },
    /// One or more tests still have `Fail` as their latest outcome.
    BlockedNotGreen { failing_tests: Vec<String> },
    /// One or more non-interrupted attempts exited non-zero without recording
    /// individual `<testcase>` failures (e.g. suite-level error/failure with
    /// zero `<testcase>` children or a fatal runner crash).
    BlockedNonZeroAttempt { attempts: Vec<(u32, i32)> },
}

impl Journal {
    /// Latest signed outcome for each `(runner, test_id)` across all recorded
    /// attempts in chronological order.
    pub(crate) fn latest_outcomes(&self) -> BTreeMap<&str, TestOutcome> {
        let mut latest = BTreeMap::new();
        for record in &self.tests {
            latest.insert(record.test_id.as_str(), record.outcome);
        }
        latest
    }

    /// Returns every `FAIL -> PASS` transition recorded across attempts on this
    /// journal's `content_key`, in deterministic `(test_id, curr_attempt)` order.
    pub(crate) fn fail_to_pass_transitions(&self) -> Vec<FailToPassTransition> {
        let mut last_failed: BTreeMap<(JournalRunner, &str), u32> = BTreeMap::new();
        let mut transitions: BTreeMap<(JournalRunner, String), FailToPassTransition> =
            BTreeMap::new();
        for record in &self.tests {
            let key = (record.runner, record.test_id.as_str());
            match record.outcome {
                TestOutcome::Fail => {
                    last_failed.insert(key, record.attempt_n);
                }
                TestOutcome::Pass => {
                    if let Some(&prev_attempt) = last_failed.get(&key)
                        && prev_attempt < record.attempt_n
                    {
                        transitions.insert(
                            (record.runner, record.test_id.clone()),
                            FailToPassTransition {
                                runner: record.runner,
                                test_id: record.test_id.clone(),
                                prev_attempt,
                                curr_attempt: record.attempt_n,
                            },
                        );
                    }
                }
                TestOutcome::Skip => {}
            }
        }
        transitions.into_values().collect()
    }

    /// Evaluates ADR 0064 Level 1 cross-commit promotion eligibility.
    pub(crate) fn l1_promotion_decision(&self) -> L1PromotionDecision {
        l1_promotion_decision(self)
    }

    /// Returns `true` iff this journal may be promoted into Level 1 cross-commit
    /// `subblocks.tsv` cache (clean pass or pure `UNRUN`-resumed pass; NEVER
    /// when any `FAIL -> PASS` transition occurred or any test remains red).
    pub(crate) fn allows_l1_promotion(&self) -> bool {
        matches!(self.l1_promotion_decision(), L1PromotionDecision::Allowed)
    }

    /// Next 1-based attempt number.
    pub(crate) fn next_attempt_n(&self) -> u32 {
        self.attempts
            .last()
            .map_or(1, |attempt| attempt.attempt_n.saturating_add(1))
    }

    /// Earliest timestamp among the journal header's `created_at` and every
    /// recorded attempt's `at` timestamp (`X-36`). Used to clamp Level 1
    /// promotion timestamps via `clamp_reused_at` so chained L2 -> L1 reuse
    /// never extends past `MAX_AGE`.
    pub(crate) fn earliest_at(&self) -> u64 {
        self.attempts
            .iter()
            .map(|attempt| attempt.at)
            .fold(self.header.created_at, std::cmp::Ord::min)
    }
}

/// Evaluates whether a Level 2 journal may promote its completed sub-block into
/// the Level 1 cross-commit cache (`subblocks.tsv`) under ADR 0064.
pub(crate) fn l1_promotion_decision(journal: &Journal) -> L1PromotionDecision {
    let failing_tests: Vec<String> = journal
        .latest_outcomes()
        .into_iter()
        .filter(|&(_, outcome)| outcome == TestOutcome::Fail)
        .map(|(test_id, _)| test_id.to_owned())
        .collect();
    if !failing_tests.is_empty() {
        return L1PromotionDecision::BlockedNotGreen { failing_tests };
    }
    let transitions = journal.fail_to_pass_transitions();
    if !transitions.is_empty() {
        return L1PromotionDecision::BlockedFailToPass { transitions };
    }
    let failed_attempts: Vec<(u32, i32)> = journal
        .attempts
        .iter()
        .filter(|attempt| !attempt.interrupted && attempt.exit_status != 0)
        .map(|attempt| (attempt.attempt_n, attempt.exit_status))
        .collect();
    if !failed_attempts.is_empty() {
        return L1PromotionDecision::BlockedNonZeroAttempt {
            attempts: failed_attempts,
        };
    }
    L1PromotionDecision::Allowed
}

/// Fail-closed guard callers invoke before writing a Level 1 `subblocks.tsv`
/// entry for a sub-block that used Level 2 resumption.
pub(crate) fn check_l1_promotion_allowed(journal: &Journal) -> Result<()> {
    match l1_promotion_decision(journal) {
        L1PromotionDecision::Allowed => Ok(()),
        L1PromotionDecision::BlockedFailToPass { transitions } => {
            let names: Vec<&str> = transitions.iter().map(|t| t.test_id.as_str()).collect();
            bail!(
                "ADR 0064 blocks Level 1 cross-commit cache promotion: {} test(s) transitioned FAIL -> PASS on resumed attempts [{}]",
                transitions.len(),
                names.join(", ")
            )
        }
        L1PromotionDecision::BlockedNotGreen { failing_tests } => {
            bail!(
                "refusing Level 1 cache promotion: {} test(s) still failing [{}]",
                failing_tests.len(),
                failing_tests.join(", ")
            )
        }
        L1PromotionDecision::BlockedNonZeroAttempt { attempts } => {
            let summary: Vec<String> = attempts
                .iter()
                .map(|(attempt_n, code)| format!("attempt {attempt_n} exit={code}"))
                .collect();
            bail!(
                "refusing Level 1 cache promotion: {} non-interrupted attempt(s) exited non-zero [{}]",
                attempts.len(),
                summary.join(", ")
            )
        }
    }
}

/// Result of attempting to load a journal for a specific `(content_key, host, order_seed)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JournalLoad {
    Valid(Journal),
    Missing,
    /// Existing journal belonged to a different `content_key`, `host`, or
    /// `order_seed`; caller must ignore it and run fresh.
    Stale(String),
    /// Existing journal failed HMAC-SHA256 verification or schema validation;
    /// caller must fail closed by ignoring it and running fresh.
    Invalid(String),
}

/// One HMAC-SHA256-signed entry in `<records>/resume-audit.tsv` (ADR 0064).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResumeAuditEntry {
    pub(crate) head: String,
    pub(crate) host: String,
    pub(crate) step: String,
    pub(crate) subblock_id: String,
    pub(crate) runner: JournalRunner,
    pub(crate) test_id: String,
    pub(crate) content_key: String,
    pub(crate) prev_attempt: u32,
    pub(crate) curr_attempt: u32,
    pub(crate) at: u64,
}

impl ResumeAuditEntry {
    /// Formats the exact ADR 0064 stderr diagnostic line mandated by Blueprint §2.4.
    pub(crate) fn warning_line(&self) -> String {
        format!(
            "warning[adr-0064-resume-fail-to-pass] step={} subblock={} runner={} test={} content_key={} prev_attempt={} curr_attempt={}",
            self.step,
            self.subblock_id,
            self.runner,
            self.test_id,
            self.content_key,
            self.prev_attempt,
            self.curr_attempt,
        )
    }
}

/// Formats a merge-commit audit note for Phase B (`just merge`) when one or
/// more resumed `FAIL -> PASS` transitions occurred on a head.
pub(crate) fn format_resume_audit_commit_note(entries: &[ResumeAuditEntry]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let items: Vec<String> = entries
        .iter()
        .map(|e| {
            format!(
                "{} {} ({} attempt {}->{})",
                e.subblock_id, e.test_id, e.runner, e.prev_attempt, e.curr_attempt
            )
        })
        .collect();
    Some(format!(
        "Resumed FAIL->PASS audit (ADR 0064): {}",
        items.join("; ")
    ))
}

/// Exact partitioned test sets computed from expected executable tests `E` and
/// an optional valid signed journal (`P`, `F`, `U`, `R = F ∪ U`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResumeSets {
    pub(crate) passed: BTreeSet<String>,
    pub(crate) failed: BTreeSet<String>,
    pub(crate) unrun: BTreeSet<String>,
    pub(crate) remaining: Vec<String>,
    /// Latest-failing outcomes in the journal whose test IDs are outside
    /// `expected` (e.g. Vitest `vitest unhandled errors` pseudo-tests).
    pub(crate) unexpected_failed: BTreeSet<String>,
    /// True when the journal contains a non-interrupted non-zero attempt after
    /// the last full clean attempt that is not explained by a recorded failure
    /// among `expected` tests (or when the latest attempt itself exited
    /// non-zero while non-interrupted).
    pub(crate) blocked_by_unexplained_non_zero: bool,
}

impl ResumeSets {
    /// Returns `true` iff every expected test has a signed `Pass` outcome,
    /// zero tests remain failed or unrun, no unexpected test ID is latest-Fail,
    /// and no unexplained non-interrupted non-zero attempt taints the journal.
    pub(crate) fn is_complete(&self) -> bool {
        self.remaining.is_empty()
            && self.failed.is_empty()
            && self.unexpected_failed.is_empty()
            && !self.blocked_by_unexplained_non_zero
    }
}

/// Computes `P`, `F`, `U`, and `R = F ∪ U` from expected executable test IDs `E`
/// and an optional verified signed journal. Never skips a `Fail` test, and
/// refuses `Complete` on any latest-failing outcome outside `expected` or any
/// unexplained non-interrupted non-zero attempt.
pub(crate) fn compute_resume_sets(
    expected: &BTreeSet<String>,
    journal: Option<&Journal>,
) -> ResumeSets {
    let latest = journal.map(Journal::latest_outcomes).unwrap_or_default();
    let mut passed = BTreeSet::new();
    let mut failed = BTreeSet::new();
    let mut unrun = BTreeSet::new();

    for test_id in expected {
        match latest.get(test_id.as_str()).copied() {
            Some(TestOutcome::Pass) => {
                passed.insert(test_id.clone());
            }
            Some(TestOutcome::Fail) => {
                failed.insert(test_id.clone());
            }
            Some(TestOutcome::Skip) | None => {
                unrun.insert(test_id.clone());
            }
        }
    }

    let unexpected_failed: BTreeSet<String> = latest
        .iter()
        .filter(|&(test_id, outcome)| *outcome == TestOutcome::Fail && !expected.contains(*test_id))
        .map(|(&test_id, _)| test_id.to_owned())
        .collect();

    let blocked_by_unexplained_non_zero =
        journal.is_some_and(|j| has_unexplained_non_zero_attempt(j, expected));

    let remaining: Vec<String> = failed.union(&unrun).cloned().collect();

    ResumeSets {
        passed,
        failed,
        unrun,
        remaining,
        unexpected_failed,
        blocked_by_unexplained_non_zero,
    }
}

fn has_unexplained_non_zero_attempt(journal: &Journal, expected: &BTreeSet<String>) -> bool {
    let Some(latest_attempt) = journal.attempts.last() else {
        return false;
    };
    let last_full_clean_attempt_n = journal
        .attempts
        .iter()
        .rev()
        .find(|attempt| {
            if attempt.interrupted || attempt.exit_status != 0 {
                return false;
            }
            let mut passed_in_attempt = BTreeSet::new();
            for rec in journal
                .tests
                .iter()
                .filter(|t| t.attempt_n == attempt.attempt_n)
            {
                match rec.outcome {
                    TestOutcome::Pass => {
                        passed_in_attempt.insert(rec.test_id.as_str());
                    }
                    TestOutcome::Fail => return false,
                    TestOutcome::Skip => {}
                }
            }
            !expected.is_empty()
                && expected
                    .iter()
                    .all(|id| passed_in_attempt.contains(id.as_str()))
        })
        .map_or(0, |a| a.attempt_n);

    for attempt in &journal.attempts {
        if attempt.attempt_n <= last_full_clean_attempt_n {
            continue;
        }
        if attempt.interrupted || attempt.exit_status == 0 {
            continue;
        }
        if attempt.attempt_n == latest_attempt.attempt_n {
            return true;
        }
        let explained_by_expected_fail = journal.tests.iter().any(|rec| {
            rec.attempt_n == attempt.attempt_n
                && rec.outcome == TestOutcome::Fail
                && expected.contains(&rec.test_id)
        });
        if !explained_by_expected_fail {
            return true;
        }
    }
    false
}

/// Optional source file & 1-based line metadata for a Vitest test, enabling
/// exact `file:line` selection when unambiguous and unique-file scoping when
/// using anchored `--testNamePattern`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VitestLocation {
    pub(crate) file: String,
    #[serde(default)]
    pub(crate) line: Option<u32>,
}

/// Strategy selected by a runner's exact resume filter builder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FilterMode {
    Empty,
    NextestInclude,
    NextestExclude,
    VitestFileLine,
    VitestNamePattern,
    PlaywrightTestList,
    PlaywrightGrep,
    PytestArgsFile,
    PytestNodeIds,
    PytestDeselect,
    RustdocExact,
}

/// One runner invocation's exact CLI arguments (guaranteed within `Limits`),
/// plus optional filter file path and contents for file-based filters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FilterBatch {
    pub(crate) args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) filter_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) filter_file_content: Option<String>,
}

/// Complete runner-specific resume filter plan across 0..N batches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResumeFilterPlan {
    pub(crate) runner: JournalRunner,
    pub(crate) mode: FilterMode,
    /// When `true` (Vitest anchored `--testNamePattern`), caller MUST omit
    /// `skip_vitest` because Vitest honors only one `--testNamePattern` and
    /// `R ∩ quarantined == ∅` has already been verified fail-closed.
    pub(crate) omit_quarantine_pattern: bool,
    pub(crate) batches: Vec<FilterBatch>,
}

/// Inputs for runner-agnostic dispatch in [`build_resume_filters`].
pub(crate) struct FilterBuildContext<'a> {
    pub(crate) runner: JournalRunner,
    pub(crate) expected: &'a BTreeSet<String>,
    pub(crate) passed: &'a BTreeSet<String>,
    pub(crate) remaining: &'a [String],
    pub(crate) quarantined: &'a BTreeSet<String>,
    /// Cargo crate name for `nextest` `package(=<crate>) & not(...)` mode and
    /// `rustdoc -p <crate>` command-footprint budgeting.
    pub(crate) package: Option<&'a str>,
    /// Package directory paths for `pytest --deselect` mode.
    pub(crate) package_paths: &'a [String],
    /// Optional Vitest `(file, line)` map keyed by canonical Vitest test ID.
    pub(crate) vitest_locations: &'a BTreeMap<String, VitestLocation>,
    /// Optional directory where file-based filters (`playwright --test-list`,
    /// `pytest @file`, `nextest` runtime resume filter file) are placed.
    pub(crate) filter_dir: Option<&'a Path>,
    pub(crate) limits: Limits,
}

/// Builds exact resume filter batches for any of the 5 runners strictly within
/// `ctx.limits`.
pub(crate) fn build_resume_filters(ctx: &FilterBuildContext<'_>) -> Result<ResumeFilterPlan> {
    if ctx.remaining.is_empty() {
        return Ok(ResumeFilterPlan {
            runner: ctx.runner,
            mode: FilterMode::Empty,
            omit_quarantine_pattern: false,
            batches: Vec::new(),
        });
    }
    match ctx.runner {
        JournalRunner::Nextest => build_nextest_filters(
            ctx.remaining,
            ctx.passed,
            ctx.package,
            ctx.filter_dir,
            ctx.limits,
        ),
        JournalRunner::Vitest => build_vitest_filters(
            ctx.remaining,
            ctx.expected,
            ctx.vitest_locations,
            ctx.quarantined,
            ctx.limits,
        ),
        JournalRunner::Playwright => {
            build_playwright_filters(ctx.remaining, ctx.passed, ctx.filter_dir, ctx.limits)
        }
        JournalRunner::Pytest => build_pytest_filters(
            ctx.remaining,
            ctx.passed,
            ctx.package_paths,
            ctx.filter_dir,
            ctx.limits,
        ),
        JournalRunner::Rustdoc => build_rustdoc_filters(ctx.remaining, ctx.package, ctx.limits),
    }
}

/// Builds exact `nextest` resume filtersets within `limits`:
/// - When `package` is known, `!passed.is_empty()`, and `|R| > |P|`, prefers
///   `--filterset=package(=<crate>) & not ((binary_id(=...) & test(=...)) | ...)`
///   if it fits in one argument & command;
/// - Otherwise (or if `not(...)` would exceed `limits`), emits batched
///   `--filterset=(binary_id(=...) & test(=...)) | ...` commands within
///   `limits` (never splitting `not(...)` across commands).
pub(crate) fn build_nextest_filters(
    remaining: &[String],
    passed: &BTreeSet<String>,
    package: Option<&str>,
    filter_dir: Option<&Path>,
    limits: Limits,
) -> Result<ResumeFilterPlan> {
    if remaining.is_empty() {
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Nextest,
            mode: FilterMode::Empty,
            omit_quarantine_pattern: false,
            batches: Vec::new(),
        });
    }

    let remaining_clauses = nextest_clauses(remaining)?;

    if let Some(pkg) = package
        && !pkg.trim().is_empty()
        && !passed.is_empty()
        && remaining.len() > passed.len()
    {
        let passed_vec: Vec<String> = passed.iter().cloned().collect();
        let passed_clauses = nextest_clauses(&passed_vec)?;
        let expr = format!("package(={pkg}) & not ({})", passed_clauses.join(" | "));
        let arg = format!("--filterset={expr}");
        if arg.len() <= limits.argument && footprint(&arg) <= limits.command {
            let (filter_file, filter_file_content) = filter_dir.map_or((None, None), |dir| {
                (
                    Some(dir.join("nextest-resume-batch-0.filter")),
                    Some(format!("{expr}\n")),
                )
            });
            return Ok(ResumeFilterPlan {
                runner: JournalRunner::Nextest,
                mode: FilterMode::NextestExclude,
                omit_quarantine_pattern: false,
                batches: vec![FilterBatch {
                    args: vec![arg],
                    filter_file,
                    filter_file_content,
                }],
            });
        }
    }

    let batches = build_nextest_include_batches(remaining_clauses, filter_dir, limits)?;

    Ok(ResumeFilterPlan {
        runner: JournalRunner::Nextest,
        mode: FilterMode::NextestInclude,
        omit_quarantine_pattern: false,
        batches,
    })
}

fn build_nextest_include_batches(
    remaining_clauses: Vec<String>,
    filter_dir: Option<&Path>,
    limits: Limits,
) -> Result<Vec<FilterBatch>> {
    const PREFIX: &str = "--filterset=";
    const SEP: &str = " | ";

    let arg_room = limits
        .argument
        .min(limits.command.saturating_sub(1 + size_of::<usize>()));
    let expr_room = arg_room.saturating_sub(PREFIX.len());

    let mut exprs = Vec::new();
    let mut open = String::new();
    for clause in remaining_clauses {
        if !open.is_empty() {
            if open.len() + SEP.len() + clause.len() <= expr_room {
                open.push_str(SEP);
                open.push_str(&clause);
                continue;
            }
            exprs.push(std::mem::take(&mut open));
        }
        ensure!(
            clause.len() <= expr_room,
            "nextest filter clause `{clause}` alone exceeds the {expr_room}-byte single-argument limit"
        );
        open.push_str(&clause);
    }
    if !open.is_empty() {
        exprs.push(open);
    }

    let mut batches = Vec::new();
    let mut current_args = Vec::new();
    let mut current_exprs = Vec::new();
    let mut current_bytes = 0_usize;

    for expr in exprs {
        let arg = format!("{PREFIX}{expr}");
        let arg_fp = footprint(&arg);
        ensure!(
            arg_fp <= limits.command,
            "nextest filter argument `{arg}` alone exceeds the {}-byte command limit",
            limits.command
        );
        if !current_args.is_empty() && current_bytes + arg_fp > limits.command {
            batches.push(make_nextest_batch(
                batches.len(),
                std::mem::take(&mut current_args),
                &current_exprs,
                filter_dir,
            ));
            current_exprs.clear();
            current_bytes = 0;
        }
        current_bytes += arg_fp;
        current_args.push(arg);
        current_exprs.push(expr);
    }
    if !current_args.is_empty() {
        batches.push(make_nextest_batch(
            batches.len(),
            current_args,
            &current_exprs,
            filter_dir,
        ));
    }
    Ok(batches)
}

fn make_nextest_batch(
    index: usize,
    args: Vec<String>,
    exprs: &[String],
    filter_dir: Option<&Path>,
) -> FilterBatch {
    let (filter_file, filter_file_content) = filter_dir.map_or((None, None), |dir| {
        let mut content = exprs.join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
        (
            Some(dir.join(format!("nextest-resume-batch-{index}.filter"))),
            Some(content),
        )
    });
    FilterBatch {
        args,
        filter_file,
        filter_file_content,
    }
}

fn escape_nextest_filterset_literal(value: &str) -> Result<String> {
    ensure!(
        !value.is_empty() && !value.chars().any(char::is_control),
        "invalid nextest filterset identifier `{value}`"
    );
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '(' | ')' | '|' | '&' | '~' | '/' | '=') || ch.is_whitespace() {
            out.push('\\');
        }
        out.push(ch);
    }
    Ok(out)
}

/// Formats one canonical nextest test ID (`<binary_id> <test_name>`) as an
/// exact nextest filterset clause with metacharacters escaped.
pub(crate) fn format_nextest_exact_clause(raw: &str) -> Result<String> {
    let parsed = TestId::parse(Runner::Nextest, raw)?;
    let binary = escape_nextest_filterset_literal(parsed.nextest_binary())?;
    let name = escape_nextest_filterset_literal(parsed.nextest_name())?;
    Ok(format!("(binary_id(={binary}) & test(={name}))"))
}

fn nextest_clauses(ids: &[String]) -> Result<Vec<String>> {
    ids.iter()
        .map(|raw| format_nextest_exact_clause(raw))
        .collect()
}

/// Builds exact `vitest` resume filters within `limits`, enforcing fail-closed
/// quarantine safety (`R ∩ quarantined == ∅`):
/// 1. When every test in `remaining` has an unambiguous `(file, line)` that no
///    passed or quarantined test shares, emits exact `file:line` positional
///    arguments batched within `limits` (`omit_quarantine_pattern = false`).
/// 2. Otherwise emits anchored inclusion regex `--testNamePattern="^(?:...)$"`
///    (via `runners::vitest_pattern` / `vitest_patterns_within`) paired with
///    only the unique test files containing each batch's tests, batched within
///    `limits`, with `omit_quarantine_pattern = true`.
pub(crate) fn build_vitest_filters(
    remaining: &[String],
    expected: &BTreeSet<String>,
    locations: &BTreeMap<String, VitestLocation>,
    quarantined: &BTreeSet<String>,
    limits: Limits,
) -> Result<ResumeFilterPlan> {
    if remaining.is_empty() {
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Vitest,
            mode: FilterMode::Empty,
            omit_quarantine_pattern: false,
            batches: Vec::new(),
        });
    }

    // Fail-closed quarantine safety invariant (Blueprint §2.2): R ∩ quarantined == ∅.
    for test_id in remaining {
        ensure!(
            !quarantined.contains(test_id),
            "refusing to build Vitest resume filter: quarantined test `{test_id}` is present in remaining set"
        );
    }

    let remaining_set: BTreeSet<&str> = remaining.iter().map(String::as_str).collect();
    if let Some(file_lines) =
        unambiguous_vitest_file_lines(remaining, &remaining_set, expected, locations, quarantined)
    {
        let batches =
            batch_positional_args(&file_lines, &[VITEST_PRE_PARSE_FLAG.to_owned()], limits)
                .context("batching Vitest file:line targets within Limits")?
                .into_iter()
                .map(|args| FilterBatch {
                    args,
                    filter_file: None,
                    filter_file_content: None,
                })
                .collect();
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Vitest,
            mode: FilterMode::VitestFileLine,
            omit_quarantine_pattern: false,
            batches,
        });
    }

    // Anchored inclusion regex + unique files per batch within Limits.
    // Partition located vs unlocated tests so mixing them never passes
    // positional file args that silently skip unlocated tests, and track
    // pattern byte length incrementally in O(N).
    let flag_prefix = "--testNamePattern=";
    let extra_footprint = footprint(VITEST_PRE_PARSE_FLAG);
    let mut located: Vec<(TestId, &str, usize)> = Vec::new();
    let mut unlocated: Vec<(TestId, usize)> = Vec::new();
    for raw in remaining {
        let id = TestId::parse(Runner::Vitest, raw)?;
        let alt_len = runners::vitest_pattern(&[&id])
            .len()
            .saturating_sub(VITEST_PATTERN_WRAPPER_LEN);
        let file = locations
            .get(raw)
            .map(|loc| loc.file.as_str())
            .filter(|f| !f.is_empty());
        if let Some(path) = file {
            located.push((id, path, alt_len));
        } else {
            unlocated.push((id, alt_len));
        }
    }

    let mut batches = Vec::new();
    batch_vitest_pattern_group(
        &located
            .iter()
            .map(|(id, file, alt_len)| (id, Some(*file), *alt_len))
            .collect::<Vec<_>>(),
        flag_prefix,
        VITEST_PRE_PARSE_FLAG,
        extra_footprint,
        VITEST_PATTERN_WRAPPER_LEN,
        limits,
        &mut batches,
    )?;
    batch_vitest_pattern_group(
        &unlocated
            .iter()
            .map(|(id, alt_len)| (id, None, *alt_len))
            .collect::<Vec<_>>(),
        flag_prefix,
        VITEST_PRE_PARSE_FLAG,
        extra_footprint,
        VITEST_PATTERN_WRAPPER_LEN,
        limits,
        &mut batches,
    )?;

    Ok(ResumeFilterPlan {
        runner: JournalRunner::Vitest,
        mode: FilterMode::VitestNamePattern,
        omit_quarantine_pattern: true,
        batches,
    })
}

fn batch_vitest_pattern_group<'a>(
    items: &[(&'a TestId, Option<&'a str>, usize)],
    flag_prefix: &str,
    pre_parse_flag: &str,
    extra_footprint: usize,
    wrapper_len: usize,
    limits: Limits,
    out: &mut Vec<FilterBatch>,
) -> Result<()> {
    let mut batch_ids: Vec<&TestId> = Vec::new();
    let mut batch_files: BTreeSet<&str> = BTreeSet::new();
    let mut batch_has_unlocated = false;
    let mut batch_alt_sum = 0_usize;
    let mut batch_files_fp = 0_usize;

    for &(id, file, alt_len) in items {
        let next_count = batch_ids.len() + 1;
        let next_alt_sum = batch_alt_sum + alt_len;
        let next_has_unlocated = batch_has_unlocated || file.is_none();
        let added_file_fp = if next_has_unlocated {
            0
        } else if let Some(path) = file
            && !batch_files.contains(path)
        {
            footprint(path)
        } else {
            0
        };
        let next_files_fp = if next_has_unlocated {
            0
        } else {
            batch_files_fp + added_file_fp
        };

        if pattern_batch_fits(
            flag_prefix,
            wrapper_len,
            next_alt_sum,
            next_count,
            next_files_fp + extra_footprint,
            limits,
        ) {
            batch_ids.push(id);
            batch_alt_sum = next_alt_sum;
            batch_has_unlocated = next_has_unlocated;
            if let Some(path) = file
                && batch_files.insert(path)
            {
                batch_files_fp += footprint(path);
            }
            continue;
        }

        if !batch_ids.is_empty() {
            out.push(render_vitest_pattern_batch(
                &batch_ids,
                &batch_files,
                batch_has_unlocated,
                flag_prefix,
                pre_parse_flag,
                limits,
            )?);
            batch_ids.clear();
            batch_files.clear();
            batch_files_fp = 0;
        }

        batch_ids.push(id);
        batch_alt_sum = alt_len;
        batch_has_unlocated = file.is_none();
        if let Some(path) = file {
            batch_files.insert(path);
            batch_files_fp = footprint(path);
        }
        let single_files_fp = if batch_has_unlocated {
            0
        } else {
            batch_files_fp
        };
        ensure!(
            pattern_batch_fits(
                flag_prefix,
                wrapper_len,
                batch_alt_sum,
                1,
                single_files_fp + extra_footprint,
                limits,
            ),
            "Vitest test `{}` alone exceeds single-argument or command Limits",
            id.as_str()
        );
    }

    if !batch_ids.is_empty() {
        out.push(render_vitest_pattern_batch(
            &batch_ids,
            &batch_files,
            batch_has_unlocated,
            flag_prefix,
            pre_parse_flag,
            limits,
        )?);
    }
    Ok(())
}

fn pattern_batch_fits(
    flag_prefix: &str,
    wrapper_len: usize,
    alt_sum: usize,
    count: usize,
    other_args_footprint: usize,
    limits: Limits,
) -> bool {
    let pattern_len = wrapper_len + alt_sum + count.saturating_sub(1);
    let arg_len = flag_prefix.len() + pattern_len;
    if arg_len > limits.argument {
        return false;
    }
    let arg_footprint = arg_len + 1 + size_of::<usize>();
    other_args_footprint + arg_footprint <= limits.command
}

fn unambiguous_vitest_file_lines(
    remaining: &[String],
    remaining_set: &BTreeSet<&str>,
    expected: &BTreeSet<String>,
    locations: &BTreeMap<String, VitestLocation>,
    quarantined: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let mut targets: BTreeSet<(&str, u32)> = BTreeSet::new();
    for test_id in remaining {
        let loc = locations.get(test_id)?;
        let line = loc.line.filter(|&n| n > 0)?;
        if loc.file.trim().is_empty() {
            return None;
        }
        targets.insert((loc.file.as_str(), line));
    }

    // Reject file:line mode if ANY non-remaining expected test or quarantined
    // test shares the same (file, line) (e.g., parameterized test.each/test.for).
    for other in expected.iter().chain(quarantined.iter()) {
        if remaining_set.contains(other.as_str()) {
            continue;
        }
        if let Some(loc) = locations.get(other)
            && let Some(line) = loc.line
            && targets.contains(&(loc.file.as_str(), line))
        {
            return None;
        }
    }

    Some(
        targets
            .into_iter()
            .map(|(file, line)| format!("{file}:{line}"))
            .collect(),
    )
}

fn render_vitest_pattern_batch(
    ids: &[&TestId],
    files: &BTreeSet<&str>,
    has_unlocated: bool,
    flag_prefix: &str,
    pre_parse_flag: &str,
    limits: Limits,
) -> Result<FilterBatch> {
    let pattern_room = limits.argument.saturating_sub(flag_prefix.len());
    let patterns = runners::vitest_patterns_within(ids, pattern_room)?;
    ensure!(
        patterns.len() == 1,
        "invariant: pre-sized Vitest batch must produce exactly 1 anchored pattern, got {}",
        patterns.len()
    );
    let mut args: Vec<String> = if has_unlocated {
        Vec::with_capacity(2)
    } else {
        files.iter().map(|f| (*f).to_owned()).collect()
    };
    args.push(pre_parse_flag.to_owned());
    args.push(format!("{flag_prefix}{}", patterns[0]));
    Ok(FilterBatch {
        args,
        filter_file: None,
        filter_file_content: None,
    })
}

/// Builds exact `playwright` resume filters within `limits`:
/// - Primary: `--test-list=<path>` containing one exact Playwright test ID
///   (`<file> › <suite> › <title>`) per line, which Playwright 1.64+ parses
///   natively without `ARG_MAX` pressure and composes cleanly with quarantine
///   `--grep-invert`.
/// - Automatic fallback to anchored `--grep=<pattern>` + unique `.spec.ts`
///   files (via `runners::playwright_patterns_within`, batched within `limits`)
///   when a test in `remaining` is a strict title-path prefix of a test in
///   `passed` (Playwright's `loadTestList` matches prefixes) or when inline
///   mode is requested (`filter_dir` is `None`).
pub(crate) fn build_playwright_filters(
    remaining: &[String],
    passed: &BTreeSet<String>,
    filter_dir: Option<&Path>,
    limits: Limits,
) -> Result<ResumeFilterPlan> {
    if remaining.is_empty() {
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Playwright,
            mode: FilterMode::Empty,
            omit_quarantine_pattern: false,
            batches: Vec::new(),
        });
    }

    let parsed_remaining: Vec<TestId> = remaining
        .iter()
        .map(|raw| TestId::parse(Runner::Playwright, raw))
        .collect::<Result<Vec<_>>>()?;

    if let Some(dir) = filter_dir
        && !playwright_has_prefix_collision(remaining, passed)
    {
        let list_path = dir.join("playwright-resume.list");
        let arg = format!("--test-list={}", list_path.display());
        ensure!(
            arg.len() <= limits.argument && footprint(&arg) <= limits.command,
            "Playwright `--test-list` argument `{arg}` exceeds host Limits"
        );
        let mut content = remaining.join("\n");
        content.push('\n');
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Playwright,
            mode: FilterMode::PlaywrightTestList,
            omit_quarantine_pattern: false,
            batches: vec![FilterBatch {
                args: vec![arg],
                filter_file: Some(list_path),
                filter_file_content: Some(content),
            }],
        });
    }

    // Fallback / inline mode: anchored `--grep=...` + unique `.spec.ts` files
    // per batch strictly within Limits (composes with quarantine --grep-invert).
    // Partition located vs unlocated tests so mixing them never restricts
    // discovery to positional spec files and silently skips unlocated tests,
    // and track pattern byte length incrementally in O(N).
    let flag_prefix = "--grep=";
    let mut located: Vec<(&TestId, &str, usize)> = Vec::new();
    let mut unlocated: Vec<(&TestId, usize)> = Vec::new();
    for id in &parsed_remaining {
        let alt_len = runners::playwright_pattern(&[id])
            .len()
            .saturating_sub(PLAYWRIGHT_PATTERN_WRAPPER_LEN);
        if let Some(spec) = playwright_spec_file(id.as_str()) {
            located.push((id, spec, alt_len));
        } else {
            unlocated.push((id, alt_len));
        }
    }

    let mut batches = Vec::new();
    batch_playwright_grep_group(
        &located
            .iter()
            .map(|&(id, spec, alt_len)| (id, Some(spec), alt_len))
            .collect::<Vec<_>>(),
        flag_prefix,
        PLAYWRIGHT_PATTERN_WRAPPER_LEN,
        limits,
        &mut batches,
    )?;
    batch_playwright_grep_group(
        &unlocated
            .iter()
            .map(|&(id, alt_len)| (id, None, alt_len))
            .collect::<Vec<_>>(),
        flag_prefix,
        PLAYWRIGHT_PATTERN_WRAPPER_LEN,
        limits,
        &mut batches,
    )?;

    Ok(ResumeFilterPlan {
        runner: JournalRunner::Playwright,
        mode: FilterMode::PlaywrightGrep,
        omit_quarantine_pattern: false,
        batches,
    })
}

fn batch_playwright_grep_group<'a>(
    items: &[(&'a TestId, Option<&'a str>, usize)],
    flag_prefix: &str,
    wrapper_len: usize,
    limits: Limits,
    out: &mut Vec<FilterBatch>,
) -> Result<()> {
    let mut batch_ids: Vec<&TestId> = Vec::new();
    let mut batch_files: BTreeSet<&str> = BTreeSet::new();
    let mut batch_has_unlocated = false;
    let mut batch_alt_sum = 0_usize;
    let mut batch_files_fp = 0_usize;

    for &(id, file, alt_len) in items {
        let next_count = batch_ids.len() + 1;
        let next_alt_sum = batch_alt_sum + alt_len;
        let next_has_unlocated = batch_has_unlocated || file.is_none();
        let added_file_fp = if next_has_unlocated {
            0
        } else if let Some(spec) = file
            && !batch_files.contains(spec)
        {
            footprint(spec)
        } else {
            0
        };
        let next_files_fp = if next_has_unlocated {
            0
        } else {
            batch_files_fp + added_file_fp
        };

        if pattern_batch_fits(
            flag_prefix,
            wrapper_len,
            next_alt_sum,
            next_count,
            next_files_fp,
            limits,
        ) {
            batch_ids.push(id);
            batch_alt_sum = next_alt_sum;
            batch_has_unlocated = next_has_unlocated;
            if let Some(spec) = file
                && batch_files.insert(spec)
            {
                batch_files_fp += footprint(spec);
            }
            continue;
        }

        if !batch_ids.is_empty() {
            out.push(render_playwright_grep_batch(
                &batch_ids,
                &batch_files,
                batch_has_unlocated,
                flag_prefix,
                limits,
            )?);
            batch_ids.clear();
            batch_files.clear();
            batch_files_fp = 0;
        }

        batch_ids.push(id);
        batch_alt_sum = alt_len;
        batch_has_unlocated = file.is_none();
        if let Some(spec) = file {
            batch_files.insert(spec);
            batch_files_fp = footprint(spec);
        }
        let single_files_fp = if batch_has_unlocated {
            0
        } else {
            batch_files_fp
        };
        ensure!(
            pattern_batch_fits(
                flag_prefix,
                wrapper_len,
                batch_alt_sum,
                1,
                single_files_fp,
                limits,
            ),
            "Playwright test `{}` alone exceeds single-argument or command Limits",
            id.as_str()
        );
    }

    if !batch_ids.is_empty() {
        out.push(render_playwright_grep_batch(
            &batch_ids,
            &batch_files,
            batch_has_unlocated,
            flag_prefix,
            limits,
        )?);
    }
    Ok(())
}

fn playwright_title_segments(id: &str) -> Vec<&str> {
    let delimiter = if id.contains('›') { "›" } else { ">" };
    id.split(delimiter).map(str::trim).collect()
}

fn playwright_has_prefix_collision(remaining: &[String], passed: &BTreeSet<String>) -> bool {
    if passed.is_empty() {
        return false;
    }
    let passed_segments: Vec<Vec<&str>> = passed
        .iter()
        .map(|p| playwright_title_segments(p))
        .collect();
    for rem in remaining {
        let rem_segs = playwright_title_segments(rem);
        for pass_segs in &passed_segments {
            if rem_segs.len() <= pass_segs.len()
                && rem_segs.iter().zip(pass_segs.iter()).all(|(a, b)| a == b)
            {
                return true;
            }
        }
    }
    false
}

fn playwright_spec_file(id: &str) -> Option<&str> {
    playwright_title_segments(id)
        .into_iter()
        .next()
        .filter(|first| !first.is_empty() && !first.starts_with('['))
}

fn render_playwright_grep_batch(
    ids: &[&TestId],
    files: &BTreeSet<&str>,
    has_unlocated: bool,
    flag_prefix: &str,
    limits: Limits,
) -> Result<FilterBatch> {
    let pattern_room = limits.argument.saturating_sub(flag_prefix.len());
    let patterns = runners::playwright_patterns_within(ids, pattern_room)?;
    ensure!(
        patterns.len() == 1,
        "invariant: pre-sized Playwright batch must produce exactly 1 anchored pattern, got {}",
        patterns.len()
    );
    let mut args: Vec<String> = if has_unlocated {
        Vec::with_capacity(1)
    } else {
        files.iter().map(|f| (*f).to_owned()).collect()
    };
    args.push(format!("{flag_prefix}{}", patterns[0]));
    Ok(FilterBatch {
        args,
        filter_file: None,
        filter_file_content: None,
    })
}

/// Builds exact `pytest` resume filters within `limits`:
/// - Uses `--deselect=<passed_node_id>` alongside `package_paths` when
///   `!package_paths.is_empty() && !passed.is_empty() && |R| > |P|`;
///   otherwise selects exact node IDs from `remaining`.
/// - When `filter_dir` is provided, writes an `@<argsfile>` (natively supported
///   by pytest's `fromfile_prefix_chars="@"`), completely avoiding `E2BIG`.
/// - When `filter_dir` is `None`, emits inline arguments strictly within
///   `limits` (automatically falling back from `--deselect` to batched node IDs
///   if `--deselect` would exceed a single command's `limits`).
pub(crate) fn build_pytest_filters(
    remaining: &[String],
    passed: &BTreeSet<String>,
    package_paths: &[String],
    filter_dir: Option<&Path>,
    limits: Limits,
) -> Result<ResumeFilterPlan> {
    if remaining.is_empty() {
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Pytest,
            mode: FilterMode::Empty,
            omit_quarantine_pattern: false,
            batches: Vec::new(),
        });
    }

    for id in remaining {
        let _ = TestId::parse(Runner::Pytest, id)?;
    }

    let prefer_deselect =
        !package_paths.is_empty() && !passed.is_empty() && remaining.len() > passed.len();

    if let Some(dir) = filter_dir {
        let args_path = dir.join("pytest-resume.args");
        let at_arg = format!("@{}", args_path.display());
        ensure!(
            at_arg.len() <= limits.argument && footprint(&at_arg) <= limits.command,
            "pytest argsfile argument `{at_arg}` exceeds host Limits"
        );
        let mut lines = Vec::new();
        if prefer_deselect {
            lines.extend(package_paths.iter().cloned());
            for p in passed {
                let _ = TestId::parse(Runner::Pytest, p)?;
                lines.push(format!("--deselect={p}"));
            }
        } else {
            lines.extend(remaining.iter().cloned());
        }
        let mut content = lines.join("\n");
        content.push('\n');
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Pytest,
            mode: FilterMode::PytestArgsFile,
            omit_quarantine_pattern: false,
            batches: vec![FilterBatch {
                args: vec![at_arg],
                filter_file: Some(args_path),
                filter_file_content: Some(content),
            }],
        });
    }

    if prefer_deselect {
        let mut deselect_args = package_paths.to_vec();
        for p in passed {
            let _ = TestId::parse(Runner::Pytest, p)?;
            deselect_args.push(format!("--deselect={p}"));
        }
        let all_fit_arg = deselect_args.iter().all(|a| a.len() <= limits.argument);
        let total_fp: usize = deselect_args.iter().map(|a| footprint(a)).sum();
        if all_fit_arg && total_fp <= limits.command {
            return Ok(ResumeFilterPlan {
                runner: JournalRunner::Pytest,
                mode: FilterMode::PytestDeselect,
                omit_quarantine_pattern: false,
                batches: vec![FilterBatch {
                    args: deselect_args,
                    filter_file: None,
                    filter_file_content: None,
                }],
            });
        }
    }

    let batches = batch_positional_args(remaining, &[], limits)
        .context("batching pytest node IDs within Limits")?
        .into_iter()
        .map(|args| FilterBatch {
            args,
            filter_file: None,
            filter_file_content: None,
        })
        .collect();
    Ok(ResumeFilterPlan {
        runner: JournalRunner::Pytest,
        mode: FilterMode::PytestNodeIds,
        omit_quarantine_pattern: false,
        batches,
    })
}

/// Parses `cargo test -p <crate> --doc -- --list` stdout into canonical
/// rustdoc test names (stripping trailing `: test` and skipping summary lines).
pub(crate) fn parse_rustdoc_list_output(text: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(name) = line.strip_suffix(": test") {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                names.insert(trimmed.to_owned());
            }
        }
    }
    names.into_iter().collect()
}

/// Builds exact `rustdoc` resume filter batches (`--exact <name1> <name2> ...`)
/// within `limits`, reserving command-line headroom for
/// `cargo test -p <crate> --doc --` when `krate` is provided.
pub(crate) fn build_rustdoc_filters(
    remaining: &[String],
    krate: Option<&str>,
    limits: Limits,
) -> Result<ResumeFilterPlan> {
    if remaining.is_empty() {
        return Ok(ResumeFilterPlan {
            runner: JournalRunner::Rustdoc,
            mode: FilterMode::Empty,
            omit_quarantine_pattern: false,
            batches: Vec::new(),
        });
    }

    for name in remaining {
        ensure!(
            !name.trim().is_empty(),
            "rustdoc test name must not be empty"
        );
    }

    let mut overhead = footprint("--exact");
    if let Some(pkg) = krate {
        overhead += footprint("test")
            + footprint("-p")
            + footprint(pkg)
            + footprint("--doc")
            + footprint("--");
    }
    let effective_limits = Limits {
        argument: limits.argument,
        command: limits.command.saturating_sub(overhead),
    };
    let fixed = vec!["--exact".to_owned()];
    // Note: `--exact` overhead was already accounted for above; pass effective
    // command budget including `--exact` to `batch_positional_args`.
    let batch_limits = Limits {
        argument: effective_limits.argument,
        command: effective_limits
            .command
            .saturating_add(footprint("--exact")),
    };
    let batches = batch_positional_args(remaining, &fixed, batch_limits)
        .context("batching rustdoc --exact test names within Limits")?
        .into_iter()
        .map(|args| FilterBatch {
            args,
            filter_file: None,
            filter_file_content: None,
        })
        .collect();

    Ok(ResumeFilterPlan {
        runner: JournalRunner::Rustdoc,
        mode: FilterMode::RustdocExact,
        omit_quarantine_pattern: false,
        batches,
    })
}

fn batch_positional_args(
    items: &[String],
    fixed: &[String],
    limits: Limits,
) -> Result<Vec<Vec<String>>> {
    let fixed_fp: usize = fixed.iter().map(|a| footprint(a)).sum();
    ensure!(
        fixed_fp <= limits.command,
        "fixed arguments alone ({fixed_fp} bytes) exceed command limit ({} bytes)",
        limits.command
    );
    let mut commands = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut size = fixed_fp;

    for item in items {
        ensure!(
            item.len() <= limits.argument,
            "argument `{item}` ({} bytes) exceeds single-argument limit ({} bytes)",
            item.len(),
            limits.argument
        );
        let item_fp = footprint(item);
        if !current.is_empty() && size + item_fp > limits.command {
            commands.push([fixed, &current].concat());
            current.clear();
            size = fixed_fp;
        }
        ensure!(
            size + item_fp <= limits.command,
            "argument `{item}` alone exceeds command limit ({} bytes)",
            limits.command
        );
        size += item_fp;
        current.push(item.clone());
    }
    if !current.is_empty() {
        commands.push([fixed, &current].concat());
    }
    Ok(commands)
}

/// Optional per-attempt side-fragments preserved alongside `attempt-<n>.xml`.
#[derive(Clone, Debug, Default)]
pub(crate) struct AttemptSideFragments<'a> {
    pub(crate) insta_refs: Option<&'a Path>,
    pub(crate) test_records_dir: Option<&'a Path>,
    pub(crate) docs_samples_counts_dir: Option<&'a Path>,
}

/// Source of per-test outcomes for [`JournalStore::record_attempt`].
pub(crate) enum AttemptOutcomeSource<'a> {
    /// Runner-emitted JUnit XML file (primary path for nextest, vitest,
    /// playwright, pytest).
    JunitFile(&'a Path),
    /// Explicit per-test outcomes (for non-JUnit runners such as `rustdoc`).
    ExplicitOutcomes(Vec<RecordedTestOutcome>),
}

/// One explicit test outcome supplied when no JUnit XML exists (`rustdoc`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedTestOutcome {
    pub(crate) test_id: String,
    pub(crate) outcome: TestOutcome,
    pub(crate) duration_ms: u64,
}

/// Inputs to [`JournalStore::record_attempt`].
pub(crate) struct RecordAttemptInput<'a> {
    pub(crate) id: &'a JournalKey,
    pub(crate) content_key: &'a ContentKey,
    pub(crate) tree: &'a str,
    pub(crate) order_seed: Option<&'a str>,
    pub(crate) runner: JournalRunner,
    pub(crate) exit_status: i32,
    pub(crate) interrupted: bool,
    pub(crate) source: AttemptOutcomeSource<'a>,
    pub(crate) side_fragments: AttemptSideFragments<'a>,
    pub(crate) at: u64,
}

/// Structured summary returned by [`JournalStore::record_attempt`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RecordAttemptReport {
    pub(crate) attempt_n: u32,
    pub(crate) recorded_tests: usize,
    pub(crate) passed: usize,
    pub(crate) failed: usize,
    pub(crate) skipped: usize,
    pub(crate) fail_to_pass: Vec<FailToPassTransition>,
    pub(crate) l1_promotion_allowed: bool,
    #[serde(default)]
    pub(crate) earliest_at: u64,
    pub(crate) journal_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) attempt_junit_path: Option<PathBuf>,
}

/// Inputs to [`JournalStore::merge_junit_into_evidence`].
pub(crate) struct MergeEvidenceInput<'a> {
    pub(crate) id: &'a JournalKey,
    pub(crate) content_key: &'a ContentKey,
    pub(crate) runner: JournalRunner,
    pub(crate) out_dir: &'a Path,
    pub(crate) invocation_id: Option<&'a str>,
    pub(crate) chunk: Option<&'a str>,
    pub(crate) insta_refs_out: Option<&'a Path>,
    pub(crate) test_records_out: Option<&'a Path>,
    pub(crate) docs_samples_counts_out: Option<&'a Path>,
}

/// Structured summary returned by [`JournalStore::merge_junit_into_evidence`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MergeJunitReport {
    pub(crate) merged_junit_path: PathBuf,
    pub(crate) manifest_path: PathBuf,
    /// Immutable raw attempt JUnit XML paths preserved on disk for ADR 0064
    /// dual-attempt flake ingestion into `GOODFETCH_RESULTS_DIR/index.jsonl`.
    pub(crate) raw_attempt_junits: Vec<PathBuf>,
    pub(crate) total_tests: usize,
    pub(crate) failures: usize,
    pub(crate) errors: usize,
    pub(crate) skipped: usize,
    pub(crate) time_seconds: f64,
    pub(crate) raw_failure_count: usize,
    pub(crate) fail_to_pass: Vec<FailToPassTransition>,
    pub(crate) l1_promotion_allowed: bool,
    #[serde(default)]
    pub(crate) earliest_at: u64,
}

/// Persistent Level 2 journal & ADR 0064 audit store rooted at `<records>`.
#[derive(Clone, Debug)]
pub(crate) struct JournalStore {
    records: PathBuf,
}

impl JournalStore {
    pub(crate) fn new(records: PathBuf) -> Self {
        Self { records }
    }

    /// Root gate records directory containing `journals/` and `resume-audit.tsv`.
    pub(crate) fn records_dir(&self) -> &Path {
        &self.records
    }

    /// Path to `<records>/journals/<host_tag>/<head>/<step>--<subblock_slug>.tsv`.
    pub(crate) fn journal_path(&self, id: &JournalKey) -> PathBuf {
        self.records
            .join(JOURNALS_DIR)
            .join(&id.host_tag)
            .join(&id.head)
            .join(format!("{}.tsv", id.file_stem()))
    }

    /// Directory `<records>/journals/<host_tag>/<head>/<step>--<subblock_slug>/`
    /// storing immutable `attempt-<n>.xml` and optional side-fragments.
    pub(crate) fn attempts_dir(&self, id: &JournalKey) -> PathBuf {
        self.records
            .join(JOURNALS_DIR)
            .join(&id.host_tag)
            .join(&id.head)
            .join(id.file_stem())
    }

    /// Path to `<records>/resume-audit.tsv`.
    pub(crate) fn resume_audit_path(&self) -> PathBuf {
        self.records.join(RESUME_AUDIT_FILE)
    }

    /// Reads and strictly verifies a journal file. Fails closed on missing,
    /// unsigned, tampered, foreign-signed, truncated, or schema-invalid input.
    pub(crate) fn read_strict(&self, key: &Key, id: &JournalKey) -> Result<Journal> {
        let path = self.journal_path(id);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading Level 2 journal {}", path.display()))?;
        parse_journal(&text, key, id)
            .with_context(|| format!("verifying Level 2 journal {}", path.display()))
    }

    /// Loads a journal for `(id, content_key, order_seed)` at `now` with
    /// fail-closed classification: any tamper, corruption, or
    /// `content_key`/`order_seed`/`MAX_AGE` mismatch returns `Invalid` or
    /// `Stale` so the caller runs fresh (`X-36`).
    pub(crate) fn load_for_content_key(
        &self,
        key: &Key,
        id: &JournalKey,
        expected_content_key: &ContentKey,
        expected_order_seed: Option<&str>,
        now: u64,
    ) -> JournalLoad {
        let path = self.journal_path(id);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return JournalLoad::Missing;
            }
            Err(error) => {
                return JournalLoad::Invalid(format!("reading {}: {error}", path.display()));
            }
        };
        let journal = match parse_journal(&text, key, id) {
            Ok(journal) => journal,
            Err(error) => return JournalLoad::Invalid(format!("{error:#}")),
        };
        if journal.header.content_key != *expected_content_key {
            return JournalLoad::Stale(format!(
                "content_key changed (journal={}, current={})",
                journal.header.content_key, expected_content_key
            ));
        }
        if journal.header.host != id.host {
            return JournalLoad::Stale(format!(
                "host fingerprint changed (journal={}, current={})",
                journal.header.host, id.host
            ));
        }
        if journal.header.order_seed.as_deref() != expected_order_seed {
            return JournalLoad::Stale(format!(
                "order_seed changed (journal={:?}, current={:?})",
                journal.header.order_seed, expected_order_seed
            ));
        }
        if past_max_age(now, journal.header.created_at) {
            return JournalLoad::Stale(format!(
                "journal expired past MAX_AGE (created_at={}, now={now})",
                journal.header.created_at
            ));
        }
        JournalLoad::Valid(journal)
    }

    /// Records one completed or interrupted attempt into the signed journal,
    /// persisting its immutable `attempt-<n>.xml` and optional side-fragments,
    /// detecting ADR 0064 `FAIL -> PASS` transitions, emitting diagnostics,
    /// and appending signed lines to `<records>/resume-audit.tsv`.
    pub(crate) fn record_attempt(
        &self,
        key: &Key,
        input: &RecordAttemptInput<'_>,
    ) -> Result<RecordAttemptReport> {
        ensure!(
            is_valid_commit_sha(input.tree),
            "invalid tree SHA {:?} for journal {}",
            input.tree,
            input.id.subblock_id
        );
        if let Some(seed) = input.order_seed {
            validate_field("order_seed", seed)?;
            ensure!(seed != NONE_MARKER, "order_seed must not be `-`");
        }

        let (mut journal, reset_attempts_dir) = self.load_or_init_journal(key, input);
        let attempt_n = journal.next_attempt_n();

        // Parse and validate outcomes BEFORE modifying disk state so malformed
        // JUnit leaves the prior journal untouched at `attempt-(n-1)`.
        let (outcomes, raw_junit_bytes, suite_level_failure) =
            load_attempt_outcomes(input.runner, &input.source)?;
        let effective_exit_status = if input.exit_status == 0 && suite_level_failure {
            1
        } else {
            input.exit_status
        };

        let new_transitions =
            detect_new_fail_to_pass(&journal.tests, input.runner, attempt_n, &outcomes);
        if !new_transitions.is_empty() {
            let _ = read_resume_audit(&self.records, key)?;
        }

        let attempts_dir = self.attempts_dir(input.id);
        if reset_attempts_dir && attempts_dir.exists() {
            std::fs::remove_dir_all(&attempts_dir)
                .with_context(|| format!("clearing stale {}", attempts_dir.display()))?;
        }
        let (junit_ref, attempt_junit_path) =
            persist_attempt_junit(&attempts_dir, attempt_n, raw_junit_bytes.as_deref())?;
        persist_attempt_side_fragments(&attempts_dir, attempt_n, &input.side_fragments)?;

        journal.attempts.push(AttemptRecord {
            attempt_n,
            exit_status: effective_exit_status,
            interrupted: input.interrupted,
            junit: junit_ref,
            at: input.at,
        });
        let (passed, failed, skipped) = push_attempt_test_records(
            &mut journal.tests,
            attempt_n,
            input.runner,
            input.at,
            &outcomes,
        );

        let journal_path = self.journal_path(input.id);
        if let Some(parent) = journal_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let rendered = render_journal(&journal, key, input.id);
        atomic_write_file(&journal_path, rendered.as_bytes())?;

        emit_and_append_fail_to_pass(&self.records, key, input, &new_transitions)?;

        Ok(RecordAttemptReport {
            attempt_n,
            recorded_tests: outcomes.len(),
            passed,
            failed,
            skipped,
            fail_to_pass: new_transitions,
            l1_promotion_allowed: journal.allows_l1_promotion(),
            earliest_at: journal.earliest_at(),
            journal_path,
            attempt_junit_path,
        })
    }

    fn load_or_init_journal(&self, key: &Key, input: &RecordAttemptInput<'_>) -> (Journal, bool) {
        match self.load_for_content_key(
            key,
            input.id,
            input.content_key,
            input.order_seed,
            input.at,
        ) {
            JournalLoad::Valid(existing) => (existing, false),
            JournalLoad::Missing | JournalLoad::Stale(_) | JournalLoad::Invalid(_) => (
                Journal {
                    header: JournalHeader {
                        content_key: input.content_key.clone(),
                        host: input.id.host.clone(),
                        tree: input.tree.to_owned(),
                        order_seed: input.order_seed.map(str::to_owned),
                        created_at: input.at,
                    },
                    attempts: Vec::new(),
                    tests: Vec::new(),
                },
                true,
            ),
        }
    }

    /// Strictly verifies the signed journal and every attempt's immutable JUnit
    /// XML SHA-256 (with canonical symlink-escape guard), merges them
    /// deterministically via [`junit::merge_attempt_junits`], writes
    /// `<out_dir>/<runner>.xml` + valid `<out_dir>/manifest.json`, unions
    /// optional side-fragments across attempts, and keeps every raw
    /// `attempt-<n>.xml` untouched on disk.
    pub(crate) fn merge_junit_into_evidence(
        &self,
        key: &Key,
        input: &MergeEvidenceInput<'_>,
    ) -> Result<MergeJunitReport> {
        let journal = self.read_strict(key, input.id)?;
        ensure!(
            journal.header.content_key == *input.content_key,
            "refusing to merge journal for {}: content_key mismatch (journal={}, expected={})",
            input.id.subblock_id,
            journal.header.content_key,
            input.content_key
        );
        ensure!(
            journal.header.host == input.id.host,
            "refusing to merge journal for {}: host fingerprint mismatch",
            input.id.subblock_id
        );
        ensure!(
            !journal.attempts.is_empty(),
            "refusing to merge journal for {}: no attempts recorded",
            input.id.subblock_id
        );

        let journals_root = self.records.join(JOURNALS_DIR);
        let attempts_dir = self.attempts_dir(input.id);
        let loaded_xmls =
            load_verified_attempt_xmls(&journals_root, &attempts_dir, input.id, &journal.attempts)?;
        let attempt_inputs: Vec<AttemptJunit<'_>> = loaded_xmls
            .iter()
            .map(|(attempt_n, _, xml)| AttemptJunit {
                attempt_n: *attempt_n,
                xml: xml.as_str(),
            })
            .collect();
        let merged: MergedJunit =
            junit::merge_attempt_junits(input.runner.as_str(), &attempt_inputs)?;

        let (merged_junit_path, manifest_path) =
            write_merged_evidence_dir(input, &journal.attempts, &merged)?;

        let raw_dir = input.out_dir.join(crate::junit::manifest::RAW_ATTEMPTS_DIR);
        std::fs::create_dir_all(&raw_dir)
            .with_context(|| format!("creating {}", raw_dir.display()))?;
        for (attempt_n, _, xml) in &loaded_xmls {
            let dest = raw_dir.join(format!("{}-attempt-{attempt_n}.xml", input.runner.as_str()));
            atomic_write_file(&dest, xml.as_bytes())?;
        }

        union_attempt_side_fragments(
            &journals_root,
            &attempts_dir,
            &journal.attempts,
            input.insta_refs_out,
            input.test_records_out,
            input.docs_samples_counts_out,
        )?;

        let raw_attempt_junits = loaded_xmls.into_iter().map(|(_, path, _)| path).collect();
        let merged_has_suite_failure = junit::has_suite_level_failure(&merged.xml)?;
        Ok(MergeJunitReport {
            merged_junit_path,
            manifest_path,
            raw_attempt_junits,
            total_tests: merged.tests,
            failures: merged.failures,
            errors: merged.errors,
            skipped: merged.skipped,
            time_seconds: merged.time_seconds,
            raw_failure_count: merged.raw_failure_records.len(),
            fail_to_pass: journal.fail_to_pass_transitions(),
            l1_promotion_allowed: journal.allows_l1_promotion()
                && merged.failures == 0
                && merged.errors == 0
                && !merged_has_suite_failure,
            earliest_at: journal.earliest_at(),
        })
    }

    /// Returns `true` if a prior journal for an empty-expected target (such as
    /// `::unowned`) contains any latest failure, non-interrupted non-zero
    /// attempt, or suite-level JUnit failure and must therefore force a fresh
    /// full-runner execution (`X-02`).
    pub(crate) fn journal_has_empty_expected_blocker(
        &self,
        id: &JournalKey,
        journal: &Journal,
    ) -> bool {
        if journal
            .latest_outcomes()
            .values()
            .any(|&outcome| outcome == TestOutcome::Fail)
        {
            return true;
        }
        if journal
            .attempts
            .iter()
            .any(|attempt| !attempt.interrupted && attempt.exit_status != 0)
        {
            return true;
        }
        let has_junit_refs = journal.attempts.iter().any(|a| a.junit.is_some());
        if !has_junit_refs {
            return false;
        }
        let journals_root = self.records.join(JOURNALS_DIR);
        let attempts_dir = self.attempts_dir(id);
        match load_verified_attempt_xmls(&journals_root, &attempts_dir, id, &journal.attempts) {
            Ok(loaded) => loaded
                .iter()
                .any(|(_, _, xml)| junit::has_suite_level_failure(xml).unwrap_or(true)),
            Err(_) => true,
        }
    }
}

/// Summary returned by [`gc_journals`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct JournalGcReport {
    pub(crate) evicted_dirs: usize,
    pub(crate) freed_bytes: u64,
}

/// Garbage-collects `<records>/journals/<host_tag>/<head>/` commit directories
/// older than `max_age_secs` at `now` (`X-36`), cleans up empty `<host_tag>/`
/// parent directories while tolerating concurrent `NotFound`/`DirectoryNotEmpty`
/// races, and leaves `<records>/resume-audit.tsv` strictly untouched so ADR 0064
/// `FAIL -> PASS` blocking (`R-9a`) survives journal pruning.
pub(crate) fn gc_journals(records: &Path, now: u64, max_age_secs: u64) -> Result<JournalGcReport> {
    let mut report = JournalGcReport::default();
    let journals_root = records.join(JOURNALS_DIR);
    let host_iter = match std::fs::read_dir(&journals_root) {
        Ok(iter) => iter,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", journals_root.display()));
        }
    };
    for host_entry in host_iter {
        let host_entry = match host_entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", journals_root.display()));
            }
        };
        let host_path = host_entry.path();
        let Ok(host_ft) = host_entry.file_type() else {
            continue;
        };
        let Some(h_tag) = host_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if host_ft.is_symlink() || !host_ft.is_dir() || !is_valid_host_tag(h_tag) {
            continue;
        }
        let head_iter = match std::fs::read_dir(&host_path) {
            Ok(iter) => iter,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", host_path.display()));
            }
        };
        for head_entry in head_iter {
            let head_entry = match head_entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", host_path.display()));
                }
            };
            let head_path = head_entry.path();
            let Ok(head_ft) = head_entry.file_type() else {
                continue;
            };
            if head_ft.is_symlink() || !head_ft.is_dir() {
                continue;
            }
            let scan = scan_journal_commit_dir(&head_path);
            let mtime = scan
                .newest_mtime
                .unwrap_or_else(|| path_mtime_secs(&head_path));
            let effective_ts = match scan.newest_tsv_ts {
                Some(tsv_ts) if mtime <= now.saturating_add(60) => tsv_ts.max(mtime),
                Some(tsv_ts) => tsv_ts,
                None => mtime,
            };
            if now.saturating_sub(effective_ts) > max_age_secs {
                match std::fs::remove_dir_all(&head_path) {
                    Ok(()) => {
                        report.evicted_dirs += 1;
                        report.freed_bytes = report.freed_bytes.saturating_add(scan.size_bytes);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("removing expired journal dir {}", head_path.display())
                        });
                    }
                }
            }
        }
        // Best-effort cleanup of empty `<host_tag>/` parent directory;
        // concurrently added journals simply make `remove_dir` fail with
        // `DirectoryNotEmpty`, which we ignore safely.
        let _ = std::fs::remove_dir(&host_path);
    }
    Ok(report)
}

#[derive(Default)]
struct JournalDirScan {
    size_bytes: u64,
    newest_mtime: Option<u64>,
    newest_tsv_ts: Option<u64>,
}

fn scan_journal_commit_dir(head_dir: &Path) -> JournalDirScan {
    let mut scan = JournalDirScan::default();
    scan_journal_dir_recursive(head_dir, true, &mut scan);
    scan
}

fn scan_journal_dir_recursive(dir: &Path, is_head_root: bool, scan: &mut JournalDirScan) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            scan_journal_dir_recursive(&path, false, scan);
        } else if ft.is_file() {
            if let Ok(meta) = entry.metadata() {
                scan.size_bytes = scan.size_bytes.saturating_add(meta.len());
                if let Ok(modified) = meta.modified()
                    && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
                {
                    let secs = dur.as_secs();
                    scan.newest_mtime = Some(scan.newest_mtime.map_or(secs, |cur| cur.max(secs)));
                }
            }
            if is_head_root
                && path.extension().and_then(|ext| ext.to_str()) == Some("tsv")
                && let Ok(text) = std::fs::read_to_string(&path)
                && let Some(tsv_ts) = newest_journal_tsv_timestamp(&text)
            {
                scan.newest_tsv_ts = Some(scan.newest_tsv_ts.map_or(tsv_ts, |cur| cur.max(tsv_ts)));
            }
        }
    }
}

fn newest_journal_tsv_timestamp(text: &str) -> Option<u64> {
    let mut newest: Option<u64> = None;
    for line in text.lines().filter(|l| !l.is_empty()) {
        let cols: Vec<&str> = line.split('\t').collect();
        let ts_str = match cols.first().copied() {
            Some(HEADER_KIND) if cols.len() >= 7 => Some(cols[5]),
            Some(ATTEMPT_KIND) if cols.len() >= 8 => Some(cols[6]),
            _ => None,
        };
        if let Some(raw) = ts_str
            && let Ok(ts) = raw.parse::<u64>()
        {
            newest = Some(newest.map_or(ts, |cur| cur.max(ts)));
        }
    }
    newest
}

fn path_mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|ts| ts.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |dur| dur.as_secs())
}

fn load_attempt_outcomes(
    runner: JournalRunner,
    source: &AttemptOutcomeSource<'_>,
) -> Result<(Vec<RecordedTestOutcome>, Option<Vec<u8>>, bool)> {
    match source {
        AttemptOutcomeSource::JunitFile(path) => {
            let bytes = std::fs::read(path)
                .with_context(|| format!("reading attempt JUnit XML {}", path.display()))?;
            let text = std::str::from_utf8(&bytes).with_context(|| {
                format!("decoding attempt JUnit XML {} as UTF-8", path.display())
            })?;
            let cases = junit::test_cases(runner.as_str(), text)
                .with_context(|| format!("parsing attempt JUnit XML {}", path.display()))?;
            let suite_level_failure = junit::has_suite_level_failure(text).with_context(|| {
                format!(
                    "checking suite-level failures in attempt JUnit XML {}",
                    path.display()
                )
            })?;
            let parsed = cases
                .into_iter()
                .map(|case| {
                    validate_field("test_id", &case.test)?;
                    Ok(RecordedTestOutcome {
                        test_id: case.test,
                        outcome: TestOutcome::from(case.ending),
                        duration_ms: seconds_to_millis(case.duration_seconds),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((parsed, Some(bytes), suite_level_failure))
        }
        AttemptOutcomeSource::ExplicitOutcomes(list) => {
            for item in list {
                validate_field("test_id", &item.test_id)?;
            }
            Ok((list.clone(), None, false))
        }
    }
}

fn persist_attempt_junit(
    attempts_dir: &Path,
    attempt_n: u32,
    raw_bytes: Option<&[u8]>,
) -> Result<(Option<AttemptJunitRef>, Option<PathBuf>)> {
    let Some(bytes) = raw_bytes else {
        return Ok((None, None));
    };
    std::fs::create_dir_all(attempts_dir)
        .with_context(|| format!("creating {}", attempts_dir.display()))?;
    let rel_name = format!("attempt-{attempt_n}.xml");
    let dest = attempts_dir.join(&rel_name);
    atomic_write_file(&dest, bytes)?;
    let sha = ContentKey::parse(&format!("{:x}", Sha256::digest(bytes)))?;
    Ok((
        Some(AttemptJunitRef {
            rel_path: rel_name,
            sha256: sha,
        }),
        Some(dest),
    ))
}

fn push_attempt_test_records(
    tests: &mut Vec<TestRecord>,
    attempt_n: u32,
    runner: JournalRunner,
    at: u64,
    outcomes: &[RecordedTestOutcome],
) -> (usize, usize, usize) {
    let mut passed = 0_usize;
    let mut failed = 0_usize;
    let mut skipped = 0_usize;
    for outcome in outcomes {
        match outcome.outcome {
            TestOutcome::Pass => passed += 1,
            TestOutcome::Fail => failed += 1,
            TestOutcome::Skip => skipped += 1,
        }
        tests.push(TestRecord {
            attempt_n,
            runner,
            test_id: outcome.test_id.clone(),
            outcome: outcome.outcome,
            duration_ms: outcome.duration_ms,
            at,
        });
    }
    (passed, failed, skipped)
}

fn emit_and_append_fail_to_pass(
    records: &Path,
    key: &Key,
    input: &RecordAttemptInput<'_>,
    transitions: &[FailToPassTransition],
) -> Result<()> {
    if transitions.is_empty() {
        return Ok(());
    }
    let audit_entries: Vec<ResumeAuditEntry> = transitions
        .iter()
        .map(|t| ResumeAuditEntry {
            head: input.id.head.clone(),
            host: input.id.host.clone(),
            step: input.id.step.clone(),
            subblock_id: input.id.subblock_id.as_str().to_owned(),
            runner: t.runner,
            test_id: t.test_id.clone(),
            content_key: input.content_key.as_str().to_owned(),
            prev_attempt: t.prev_attempt,
            curr_attempt: t.curr_attempt,
            at: input.at,
        })
        .collect();
    for entry in &audit_entries {
        output::error(&entry.warning_line());
    }
    append_resume_audit(records, key, &audit_entries)
}

fn load_verified_attempt_xmls(
    journals_root: &Path,
    attempts_dir: &Path,
    id: &JournalKey,
    attempts: &[AttemptRecord],
) -> Result<Vec<(u32, PathBuf, String)>> {
    let canonical_attempts =
        ensure_real_dir_under(journals_root, attempts_dir).with_context(|| {
            format!(
                "validating journal attempts directory {}",
                attempts_dir.display()
            )
        })?;
    let mut loaded_xmls = Vec::with_capacity(attempts.len());
    for attempt in attempts {
        let Some(junit_ref) = &attempt.junit else {
            bail!(
                "attempt {} of {} has no JUnit XML recorded; cannot merge JUnit",
                attempt.attempt_n,
                id.subblock_id
            );
        };
        validate_attempt_rel_path(&junit_ref.rel_path)?;
        let raw_path = attempts_dir.join(&junit_ref.rel_path);
        let canonical_file =
            ensure_real_file_under(&canonical_attempts, &raw_path).with_context(|| {
                format!(
                    "validating attempt {} JUnit {}",
                    attempt.attempt_n,
                    raw_path.display()
                )
            })?;
        let bytes = std::fs::read(&canonical_file).with_context(|| {
            format!(
                "reading attempt {} JUnit {}",
                attempt.attempt_n,
                canonical_file.display()
            )
        })?;
        let actual_sha = format!("{:x}", Sha256::digest(&bytes));
        ensure!(
            actual_sha == junit_ref.sha256.as_str(),
            "attempt {} JUnit {} SHA-256 mismatch: expected {}, got {actual_sha}",
            attempt.attempt_n,
            raw_path.display(),
            junit_ref.sha256
        );
        let xml = String::from_utf8(bytes).with_context(|| {
            format!(
                "decoding attempt {} JUnit {} as UTF-8",
                attempt.attempt_n,
                raw_path.display()
            )
        })?;
        loaded_xmls.push((attempt.attempt_n, raw_path, xml));
    }
    Ok(loaded_xmls)
}

fn write_merged_evidence_dir(
    input: &MergeEvidenceInput<'_>,
    attempts: &[AttemptRecord],
    merged: &MergedJunit,
) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(input.out_dir)
        .with_context(|| format!("creating {}", input.out_dir.display()))?;
    let xml_file_name = format!("{}.xml", input.runner.as_str());
    let merged_junit_path = input.out_dir.join(&xml_file_name);
    atomic_write_file(&merged_junit_path, merged.xml.as_bytes())?;

    let final_attempt_clean = attempts
        .last()
        .is_some_and(|a| a.exit_status == 0 && !a.interrupted);
    let merged_exit = if merged.failures == 0 && merged.errors == 0 && final_attempt_clean {
        0
    } else {
        attempts
            .iter()
            .rev()
            .find_map(|a| (a.exit_status != 0).then_some(a.exit_status))
            .unwrap_or(1)
    };
    let invocation_id = input.invocation_id.map_or_else(
        || format!("journal-{}", input.id.file_stem()),
        str::to_owned,
    );
    let manifest = EvidenceManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        invocation_id,
        step: input.id.step.clone(),
        chunk: input.chunk.map(str::to_owned),
        exit_status: merged_exit,
        runners: vec![RunnerEvidence {
            runner: input.runner.as_str().to_owned(),
            exit_status: merged_exit,
            junit_paths: vec![xml_file_name],
        }],
        phases: Vec::new(),
        non_test_failures: Vec::new(),
    };
    let mut manifest_json =
        serde_json::to_string_pretty(&manifest).context("serializing merged evidence manifest")?;
    manifest_json.push('\n');
    let manifest_path = input.out_dir.join(MANIFEST_FILE);
    atomic_write_file(&manifest_path, manifest_json.as_bytes())?;
    let _ = crate::junit::manifest::read_manifest(input.out_dir)?;
    Ok((merged_junit_path, manifest_path))
}

fn detect_new_fail_to_pass(
    prior_tests: &[TestRecord],
    runner: JournalRunner,
    current_attempt_n: u32,
    current_outcomes: &[RecordedTestOutcome],
) -> Vec<FailToPassTransition> {
    let mut last_failed: BTreeMap<&str, u32> = BTreeMap::new();
    for record in prior_tests {
        if record.runner == runner && record.outcome == TestOutcome::Fail {
            last_failed.insert(record.test_id.as_str(), record.attempt_n);
        }
    }

    let mut transitions: BTreeMap<String, FailToPassTransition> = BTreeMap::new();
    for outcome in current_outcomes {
        if outcome.outcome == TestOutcome::Pass
            && let Some(&prev_attempt) = last_failed.get(outcome.test_id.as_str())
            && prev_attempt < current_attempt_n
        {
            transitions.insert(
                outcome.test_id.clone(),
                FailToPassTransition {
                    runner,
                    test_id: outcome.test_id.clone(),
                    prev_attempt,
                    curr_attempt: current_attempt_n,
                },
            );
        }
    }
    transitions.into_values().collect()
}

/// Renders one HMAC-SHA256-signed line for `<records>/resume-audit.tsv`.
pub(crate) fn render_resume_audit_line(entry: &ResumeAuditEntry, key: &Key) -> String {
    let mut payload = String::new();
    let _ = write!(
        payload,
        "{RESUME_AUDIT_KIND}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        entry.head,
        entry.host,
        entry.step,
        entry.subblock_id,
        entry.runner.as_str(),
        entry.test_id,
        entry.content_key,
        entry.prev_attempt,
        entry.curr_attempt,
        entry.at,
    );
    signed_line(RESUME_AUDIT_DOMAIN, &payload, key)
}

/// Parses and strictly verifies every line of `resume-audit.tsv` under `key`
/// and domain `resume-audit-v1`.
pub(crate) fn parse_resume_audit(text: &str, key: &Key) -> Result<Vec<ResumeAuditEntry>> {
    let mut entries = Vec::new();
    for (number, signed) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
    {
        let payload = match signed.rsplit_once('\t') {
            Some((payload, mac)) if key.signed(RESUME_AUDIT_DOMAIN, payload, mac) => payload,
            _ => bail!(
                "line {} of {RESUME_AUDIT_FILE} is not signed by this host's gate key",
                number + 1
            ),
        };
        let fields: Vec<&str> = payload.split('\t').collect();
        let [
            kind,
            head,
            host,
            step,
            subblock_id,
            runner,
            test_id,
            content_key,
            prev_attempt,
            curr_attempt,
            at,
        ] = fields.as_slice()
        else {
            bail!(
                "line {} of {RESUME_AUDIT_FILE} has unrecognized format: {payload:?}",
                number + 1
            );
        };
        ensure!(
            *kind == RESUME_AUDIT_KIND,
            "line {} of {RESUME_AUDIT_FILE} has unknown kind {kind:?}",
            number + 1
        );
        ensure!(
            is_valid_commit_sha(head),
            "line {} of {RESUME_AUDIT_FILE} has invalid head SHA {head:?}",
            number + 1
        );
        validate_field("host", host)?;
        validate_step(step)?;
        let _ = SubblockId::parse(subblock_id)?;
        let runner = JournalRunner::parse(runner)?;
        validate_field("test_id", test_id)?;
        let _ = ContentKey::parse(content_key)?;
        let prev_attempt: u32 = prev_attempt.parse().with_context(|| {
            format!(
                "line {} of {RESUME_AUDIT_FILE} has invalid prev_attempt {prev_attempt:?}",
                number + 1
            )
        })?;
        let curr_attempt: u32 = curr_attempt.parse().with_context(|| {
            format!(
                "line {} of {RESUME_AUDIT_FILE} has invalid curr_attempt {curr_attempt:?}",
                number + 1
            )
        })?;
        ensure!(
            prev_attempt >= 1 && curr_attempt > prev_attempt,
            "line {} of {RESUME_AUDIT_FILE} has non-increasing attempts {prev_attempt}->{curr_attempt}",
            number + 1
        );
        let at: u64 = at.parse().with_context(|| {
            format!(
                "line {} of {RESUME_AUDIT_FILE} has invalid timestamp {at:?}",
                number + 1
            )
        })?;
        entries.push(ResumeAuditEntry {
            head: (*head).to_owned(),
            host: (*host).to_owned(),
            step: (*step).to_owned(),
            subblock_id: (*subblock_id).to_owned(),
            runner,
            test_id: (*test_id).to_owned(),
            content_key: (*content_key).to_owned(),
            prev_attempt,
            curr_attempt,
            at,
        });
    }
    Ok(entries)
}

/// Reads and verifies `<records>/resume-audit.tsv` (empty when absent; fails
/// closed on any tampered or unsigned line).
pub(crate) fn read_resume_audit(records: &Path, key: &Key) -> Result<Vec<ResumeAuditEntry>> {
    let path = records.join(RESUME_AUDIT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    parse_resume_audit(&text, key).with_context(|| format!("reading {}", path.display()))
}

/// Appends HMAC-SHA256-signed ADR 0064 entries to `<records>/resume-audit.tsv`,
/// failing closed if existing entries fail verification.
pub(crate) fn append_resume_audit(
    records: &Path,
    key: &Key,
    entries: &[ResumeAuditEntry],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let _ = read_resume_audit(records, key)?;
    std::fs::create_dir_all(records).with_context(|| format!("creating {}", records.display()))?;
    let mut buf = String::new();
    for entry in entries {
        buf.push_str(&render_resume_audit_line(entry, key));
    }
    output::append(&records.join(RESUME_AUDIT_FILE), &buf)
}

/// Renders an entire [`Journal`] with per-line HMAC-SHA256 signatures under
/// `id.signing_domain()`.
pub(crate) fn render_journal(journal: &Journal, key: &Key, id: &JournalKey) -> String {
    let domain = id.signing_domain();
    let mut out = String::new();

    let seed = journal.header.order_seed.as_deref().unwrap_or(NONE_MARKER);
    let header_payload = format!(
        "{HEADER_KIND}\t{}\t{}\t{}\t{seed}\t{}",
        journal.header.content_key,
        journal.header.host,
        journal.header.tree,
        journal.header.created_at
    );
    out.push_str(&signed_line(&domain, &header_payload, key));

    let mut tests_by_attempt: BTreeMap<u32, Vec<&TestRecord>> = BTreeMap::new();
    for record in &journal.tests {
        tests_by_attempt
            .entry(record.attempt_n)
            .or_default()
            .push(record);
    }

    for attempt in &journal.attempts {
        let interrupted = u8::from(attempt.interrupted);
        let (rel, sha) = match &attempt.junit {
            Some(j) => (j.rel_path.as_str(), j.sha256.as_str()),
            None => (NONE_MARKER, NONE_MARKER),
        };
        let attempt_payload = format!(
            "{ATTEMPT_KIND}\t{}\t{}\t{interrupted}\t{rel}\t{sha}\t{}",
            attempt.attempt_n, attempt.exit_status, attempt.at
        );
        out.push_str(&signed_line(&domain, &attempt_payload, key));

        if let Some(records) = tests_by_attempt.get(&attempt.attempt_n) {
            for record in records {
                let test_payload = format!(
                    "{TEST_KIND}\t{}\t{}\t{}\t{}\t{}\t{}",
                    record.attempt_n,
                    record.runner.as_str(),
                    record.test_id,
                    record.outcome.as_str(),
                    record.duration_ms,
                    record.at,
                );
                out.push_str(&signed_line(&domain, &test_payload, key));
            }
        }
    }

    out
}

/// Parses and strictly verifies every line of a Level 2 journal under `key`
/// and `id.signing_domain()`.
pub(crate) fn parse_journal(text: &str, key: &Key, id: &JournalKey) -> Result<Journal> {
    let domain = id.signing_domain();
    let mut header: Option<JournalHeader> = None;
    let mut attempts: Vec<AttemptRecord> = Vec::new();
    let mut tests: Vec<TestRecord> = Vec::new();
    let mut current_attempt_n: Option<u32> = None;

    for (number, signed) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
    {
        let line_no = number + 1;
        let payload = match signed.rsplit_once('\t') {
            Some((payload, mac)) if key.signed(&domain, payload, mac) => payload,
            _ => bail!("line {line_no} of journal is not signed for `{domain}`"),
        };
        let fields: Vec<&str> = payload.split('\t').collect();
        match fields.as_slice() {
            [HEADER_KIND, rest @ ..] => {
                ensure!(
                    header.is_none(),
                    "line {line_no} of journal has duplicate header"
                );
                header = Some(parse_header_fields(rest, line_no, &id.host_tag)?);
            }
            [ATTEMPT_KIND, rest @ ..] => {
                ensure!(
                    header.is_some(),
                    "line {line_no} of journal has attempt before header"
                );
                let attempt = parse_attempt_fields(rest, line_no, current_attempt_n)?;
                current_attempt_n = Some(attempt.attempt_n);
                attempts.push(attempt);
            }
            [TEST_KIND, rest @ ..] => {
                ensure!(
                    header.is_some(),
                    "line {line_no} of journal has test outcome before header"
                );
                tests.push(parse_test_fields(rest, line_no, current_attempt_n)?);
            }
            _ => bail!("line {line_no} of journal has unrecognized format: {payload:?}"),
        }
    }

    let header = header.context("journal is empty or missing its signed header line")?;
    Ok(Journal {
        header,
        attempts,
        tests,
    })
}

fn parse_header_fields(
    fields: &[&str],
    line_no: usize,
    expected_host_tag: &str,
) -> Result<JournalHeader> {
    let [content_key, host, tree, order_seed, created_at] = fields else {
        bail!("line {line_no} of journal has malformed header");
    };
    let content_key =
        ContentKey::parse(content_key).with_context(|| format!("line {line_no} of journal"))?;
    validate_field("host", host)?;
    ensure!(
        host_tag(host) == expected_host_tag,
        "line {line_no} of journal names host whose tag {} != slot tag {expected_host_tag}",
        host_tag(host)
    );
    ensure!(
        is_valid_commit_sha(tree),
        "line {line_no} of journal has invalid tree SHA {tree:?}"
    );
    let order_seed = if *order_seed == NONE_MARKER {
        None
    } else {
        validate_field("order_seed", order_seed)?;
        Some((*order_seed).to_owned())
    };
    let created_at: u64 = created_at
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid created_at"))?;
    Ok(JournalHeader {
        content_key,
        host: (*host).to_owned(),
        tree: (*tree).to_owned(),
        order_seed,
        created_at,
    })
}

fn parse_attempt_fields(
    fields: &[&str],
    line_no: usize,
    current_attempt_n: Option<u32>,
) -> Result<AttemptRecord> {
    let [
        attempt_n,
        exit_status,
        interrupted,
        junit_rel,
        junit_sha,
        at,
    ] = fields
    else {
        bail!("line {line_no} of journal has malformed attempt line");
    };
    let attempt_n: u32 = attempt_n
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid attempt_n"))?;
    let expected_next = current_attempt_n.map_or(1, |n| n.saturating_add(1));
    ensure!(
        attempt_n == expected_next,
        "line {line_no} of journal has out-of-sequence attempt_n {attempt_n} (expected {expected_next})"
    );
    let exit_status: i32 = exit_status
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid exit_status"))?;
    let interrupted = match *interrupted {
        "0" => false,
        "1" => true,
        other => bail!(
            "line {line_no} of journal has invalid interrupted flag {other:?} (expected 0 or 1)"
        ),
    };
    let junit = match (*junit_rel, *junit_sha) {
        (NONE_MARKER, NONE_MARKER) => None,
        (rel, sha) if rel != NONE_MARKER && sha != NONE_MARKER => {
            validate_attempt_rel_path(rel).with_context(|| format!("line {line_no} of journal"))?;
            let sha256 =
                ContentKey::parse(sha).with_context(|| format!("line {line_no} of journal"))?;
            Some(AttemptJunitRef {
                rel_path: rel.to_owned(),
                sha256,
            })
        }
        _ => bail!("line {line_no} of journal has mismatched junit_rel_path / junit_sha256"),
    };
    let at: u64 = at
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid timestamp"))?;
    Ok(AttemptRecord {
        attempt_n,
        exit_status,
        interrupted,
        junit,
        at,
    })
}

fn parse_test_fields(
    fields: &[&str],
    line_no: usize,
    current_attempt_n: Option<u32>,
) -> Result<TestRecord> {
    let [attempt_n, runner, test_id, outcome, duration_ms, at] = fields else {
        bail!("line {line_no} of journal has malformed test line");
    };
    let attempt_n: u32 = attempt_n
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid attempt_n"))?;
    ensure!(
        current_attempt_n == Some(attempt_n),
        "line {line_no} of journal references attempt {attempt_n}, expected active attempt {current_attempt_n:?}"
    );
    let runner =
        JournalRunner::parse(runner).with_context(|| format!("line {line_no} of journal"))?;
    validate_field("test_id", test_id)?;
    let outcome =
        TestOutcome::parse(outcome).with_context(|| format!("line {line_no} of journal"))?;
    let duration_ms: u64 = duration_ms
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid duration_ms"))?;
    let at: u64 = at
        .parse()
        .with_context(|| format!("line {line_no} of journal has invalid timestamp"))?;
    Ok(TestRecord {
        attempt_n,
        runner,
        test_id: (*test_id).to_owned(),
        outcome,
        duration_ms,
        at,
    })
}

fn persist_attempt_side_fragments(
    attempts_dir: &Path,
    attempt_n: u32,
    fragments: &AttemptSideFragments<'_>,
) -> Result<()> {
    if let Some(insta_src) = fragments.insta_refs
        && insta_src.is_file()
    {
        std::fs::create_dir_all(attempts_dir)
            .with_context(|| format!("creating {}", attempts_dir.display()))?;
        let dest = attempts_dir.join(format!("attempt-{attempt_n}.insta-refs.txt"));
        std::fs::copy(insta_src, &dest)
            .with_context(|| format!("copying {} -> {}", insta_src.display(), dest.display()))?;
    }
    if let Some(records_src) = fragments.test_records_dir
        && records_src.is_dir()
    {
        let dest = attempts_dir.join(format!("attempt-{attempt_n}.test-records"));
        let _ = copy_dir_files(records_src, &dest)?;
    }
    if let Some(counts_src) = fragments.docs_samples_counts_dir
        && counts_src.is_dir()
    {
        let dest = attempts_dir.join(format!("attempt-{attempt_n}.docs-samples-counts"));
        let _ = copy_dir_files(counts_src, &dest)?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DocsSamplesCountKey {
    runner: String,
    product: String,
    check: Option<String>,
}

#[derive(Clone, Debug)]
struct MergedDocsSamplesCount {
    count: u64,
    run_id: Option<String>,
}

#[derive(Default)]
struct MergedDocsSamplesFile {
    was_array_form: bool,
    entries: BTreeMap<DocsSamplesCountKey, MergedDocsSamplesCount>,
}

fn union_attempt_side_fragments(
    journals_root: &Path,
    attempts_dir: &Path,
    attempts: &[AttemptRecord],
    insta_refs_out: Option<&Path>,
    test_records_out: Option<&Path>,
    docs_samples_counts_out: Option<&Path>,
) -> Result<()> {
    if insta_refs_out.is_none() && test_records_out.is_none() && docs_samples_counts_out.is_none() {
        return Ok(());
    }
    let canonical_attempts =
        ensure_real_dir_under(journals_root, attempts_dir).with_context(|| {
            format!(
                "validating journal attempts directory {}",
                attempts_dir.display()
            )
        })?;

    if let Some(dest) = insta_refs_out {
        let mut lines = BTreeSet::new();
        for attempt in attempts {
            let src = attempts_dir.join(format!("attempt-{}.insta-refs.txt", attempt.attempt_n));
            if !path_exists_no_follow(&src)? {
                continue;
            }
            let canonical_file = ensure_real_file_under(&canonical_attempts, &src)
                .with_context(|| format!("validating {}", src.display()))?;
            let text = std::fs::read_to_string(&canonical_file)
                .with_context(|| format!("reading {}", canonical_file.display()))?;
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                lines.insert(line.to_owned());
            }
        }
        if !lines.is_empty() {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            let mut joined = lines.into_iter().collect::<Vec<_>>().join("\n");
            joined.push('\n');
            atomic_write_file(dest, joined.as_bytes())?;
        }
    }

    if let Some(dest) = test_records_out {
        for attempt in attempts {
            let src = attempts_dir.join(format!("attempt-{}.test-records", attempt.attempt_n));
            if !path_exists_no_follow(&src)? {
                continue;
            }
            let _ = copy_dir_files_under(&canonical_attempts, &src, dest)?;
        }
    }

    if let Some(dest) = docs_samples_counts_out {
        merge_docs_samples_counts_across_attempts(
            &canonical_attempts,
            attempts_dir,
            attempts,
            dest,
        )?;
    }
    Ok(())
}

fn path_exists_no_follow(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("reading metadata of {}", path.display())),
    }
}

fn merge_docs_samples_counts_across_attempts(
    canonical_attempts: &Path,
    attempts_dir: &Path,
    attempts: &[AttemptRecord],
    dest_dir: &Path,
) -> Result<()> {
    let mut merged_json_files: BTreeMap<String, MergedDocsSamplesFile> = BTreeMap::new();
    let mut non_json_files: BTreeMap<String, PathBuf> = BTreeMap::new();

    for attempt in attempts {
        let src = attempts_dir.join(format!("attempt-{}.docs-samples-counts", attempt.attempt_n));
        if !path_exists_no_follow(&src)? {
            continue;
        }
        let canonical_src = ensure_real_dir_under(canonical_attempts, &src)
            .with_context(|| format!("validating {}", src.display()))?;
        let mut files = Vec::new();
        collect_regular_files_checked(&canonical_src, &canonical_src, &mut files)?;
        files.sort_by(|(a, _), (b, _)| a.cmp(b));

        for (rel, full) in files {
            let is_json = Path::new(&rel)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            if !is_json {
                non_json_files.insert(rel, full);
                continue;
            }
            let raw = std::fs::read_to_string(&full)
                .with_context(|| format!("reading {}", full.display()))?;
            let value: serde_json::Value = serde_json::from_str(&raw)
                .with_context(|| format!("parsing docs-samples-counts JSON {}", full.display()))?;
            let target = merged_json_files.entry(rel).or_default();
            accumulate_docs_samples_count_value(&value, target)
                .with_context(|| format!("merging docs-samples-counts JSON {}", full.display()))?;
        }
    }

    if !merged_json_files.is_empty() || !non_json_files.is_empty() {
        std::fs::create_dir_all(dest_dir)
            .with_context(|| format!("creating {}", dest_dir.display()))?;
    }
    for (rel, full) in non_json_files {
        let dst = dest_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::copy(&full, &dst)
            .with_context(|| format!("copying {} -> {}", full.display(), dst.display()))?;
    }
    for (rel, merged) in merged_json_files {
        let dst = dest_dir.join(&rel);
        let serialized = serialize_merged_docs_samples_file(&merged)?;
        atomic_write_file(&dst, serialized.as_bytes())?;
    }
    Ok(())
}

fn accumulate_docs_samples_count_value(
    value: &serde_json::Value,
    target: &mut MergedDocsSamplesFile,
) -> Result<()> {
    let object = value
        .as_object()
        .context("docs-samples-counts JSON root must be an object")?;
    if let Some(counts) = object.get("counts") {
        target.was_array_form = true;
        let items = counts
            .as_array()
            .context("docs-samples-counts `counts` field must be an array")?;
        for item in items {
            accumulate_docs_samples_count_entry(item, target)?;
        }
    } else {
        accumulate_docs_samples_count_entry(value, target)?;
    }
    Ok(())
}

fn accumulate_docs_samples_count_entry(
    value: &serde_json::Value,
    target: &mut MergedDocsSamplesFile,
) -> Result<()> {
    let obj = value
        .as_object()
        .context("docs-samples-counts entry must be an object")?;
    let runner = obj
        .get("runner")
        .and_then(serde_json::Value::as_str)
        .context("docs-samples-counts entry missing string `runner`")?
        .to_owned();
    let product = obj
        .get("product")
        .and_then(serde_json::Value::as_str)
        .context("docs-samples-counts entry missing string `product`")?
        .to_owned();
    let count = obj
        .get("count")
        .and_then(serde_json::Value::as_u64)
        .context("docs-samples-counts entry missing integer `count`")?;
    let check = obj
        .get("check")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let run_id = obj
        .get("run_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);

    let key = DocsSamplesCountKey {
        runner,
        product,
        check,
    };
    target
        .entries
        .entry(key)
        .and_modify(|existing| {
            existing.count = existing.count.saturating_add(count);
            if run_id.is_some() {
                existing.run_id.clone_from(&run_id);
            }
        })
        .or_insert(MergedDocsSamplesCount { count, run_id });
    Ok(())
}

fn serialize_merged_docs_samples_file(merged: &MergedDocsSamplesFile) -> Result<String> {
    let entries: Vec<serde_json::Value> = merged
        .entries
        .iter()
        .map(|(key, value)| {
            let mut map = serde_json::Map::new();
            map.insert(
                "runner".to_owned(),
                serde_json::Value::String(key.runner.clone()),
            );
            map.insert(
                "product".to_owned(),
                serde_json::Value::String(key.product.clone()),
            );
            map.insert("count".to_owned(), serde_json::Value::from(value.count));
            if let Some(check) = &key.check {
                map.insert("check".to_owned(), serde_json::Value::String(check.clone()));
            }
            if let Some(run_id) = &value.run_id {
                map.insert(
                    "run_id".to_owned(),
                    serde_json::Value::String(run_id.clone()),
                );
            }
            serde_json::Value::Object(map)
        })
        .collect();
    let root = if !merged.was_array_form && entries.len() == 1 {
        entries.into_iter().next().expect("invariant: len == 1")
    } else {
        serde_json::json!({ "counts": entries })
    };
    let mut rendered =
        serde_json::to_string_pretty(&root).context("serializing merged docs-samples-counts")?;
    rendered.push('\n');
    Ok(rendered)
}

fn validate_field(name: &str, value: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty()
            && !value
                .bytes()
                .any(|b| matches!(b, b'\t' | b'\n' | b'\r' | 0)),
        "invalid {name} {value:?}: must be non-empty and contain no tab, newline, or NUL"
    );
    Ok(())
}

fn validate_attempt_rel_path(rel: &str) -> Result<()> {
    ensure!(!rel.is_empty(), "attempt JUnit relative path is empty");
    let path = Path::new(rel);
    ensure!(
        !path.is_absolute(),
        "attempt JUnit path must be relative, not {rel:?}"
    );
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => bail!(
            "attempt JUnit path {rel:?} must be a single filename inside the attempts directory"
        ),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "non-negative finite seconds clamped to exact f64 integer range before u64 conversion"
)]
fn seconds_to_millis(seconds: f64) -> u64 {
    const MAX_EXACT_MILLIS: f64 = 9_007_199_254_740_991.0;
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let ms = (seconds * 1000.0).round();
    if ms >= MAX_EXACT_MILLIS {
        u64::MAX
    } else {
        ms as u64
    }
}

// ---------------------------------------------------------------------------
// CLI subcommands: `xtask gate journal {plan, record, merge-junit}`
// ---------------------------------------------------------------------------

/// Subcommands of `xtask gate journal`.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Computes remaining tests (`R = F ∪ U`) and runner-specific exact resume
    /// filter batches within `repeat::Limits::of_host`.
    Plan(PlanArguments),
    /// Records one runner attempt's JUnit (or explicit outcomes for rustdoc)
    /// into the signed journal and audits any ADR 0064 `FAIL -> PASS`
    /// transitions in `<records>/resume-audit.tsv`.
    Record(RecordArguments),
    /// Verifies and deterministically merges all recorded attempt JUnit XMLs
    /// into an immutable evidence directory (`manifest.json` + `<runner>.xml`)
    /// without altering raw attempt files.
    MergeJunit(MergeJunitArguments),
}

/// CLI arguments for `xtask gate journal plan`.
#[derive(clap::Args)]
pub(crate) struct PlanArguments {
    /// Shared gate records directory.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`).
    #[arg(long)]
    head: String,
    /// Full host fingerprint.
    #[arg(long)]
    host: String,
    /// Gate step name (e.g. `t2-suite`).
    #[arg(long)]
    step: String,
    /// Canonical logical sub-block ID (e.g. `nextest:goodfetch-engine`).
    #[arg(long)]
    subblock: String,
    /// Test runner (`nextest`, `vitest`, `playwright`, `pytest`, `rustdoc`).
    #[arg(long, value_enum)]
    runner: JournalRunner,
    /// 64-char lowercase hex sub-block `content_key`.
    #[arg(long)]
    content_key: String,
    /// Optional `GOODFETCH_ORDER_SEED` (omitted when seedless).
    #[arg(long)]
    order_seed: Option<String>,
    /// File listing expected executable test IDs `E`, one per line.
    #[arg(long)]
    expected_file: PathBuf,
    /// Optional JSON file mapping Vitest test IDs to `{"file": "...", "line": 42}`
    /// (or array of `{"id": "...", "file": "...", "line": 42}`).
    #[arg(long)]
    vitest_meta: Option<PathBuf>,
    /// Optional file listing quarantined test IDs for this runner, one per line.
    #[arg(long)]
    quarantined_file: Option<PathBuf>,
    /// Also load quarantined test IDs for this runner from workspace `quarantine.toml`.
    #[arg(long)]
    use_workspace_quarantine: bool,
    /// Cargo crate name for `nextest` `not(...)` mode or `rustdoc -p <crate>`.
    #[arg(long)]
    package: Option<String>,
    /// Package directory paths for `pytest --deselect` mode.
    #[arg(long = "package-path")]
    package_paths: Vec<String>,
    /// Optional directory where file-based resume filters (`playwright --test-list`,
    /// `pytest @argsfile`, `nextest` filter files) are written.
    #[arg(long)]
    filter_dir: Option<PathBuf>,
    /// Bypass Level 2 journal completely (`--no-resume` / `GOODFETCH_GATE_NO_RESUME=1`).
    #[arg(long)]
    no_resume: bool,
    /// Override single-argument byte limit (defaults to `Limits::of_host`).
    #[arg(long)]
    max_arg_bytes: Option<usize>,
    /// Override total command byte limit (defaults to `Limits::of_host`).
    #[arg(long)]
    max_command_bytes: Option<usize>,
}

/// CLI arguments for `xtask gate journal record`.
#[derive(clap::Args)]
pub(crate) struct RecordArguments {
    /// Shared gate records directory.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`).
    #[arg(long)]
    head: String,
    /// Committed git tree SHA (`HEAD^{tree}`).
    #[arg(long)]
    tree: String,
    /// Full host fingerprint.
    #[arg(long)]
    host: String,
    /// Gate step name.
    #[arg(long)]
    step: String,
    /// Canonical logical sub-block ID.
    #[arg(long)]
    subblock: String,
    /// Test runner (`nextest`, `vitest`, `playwright`, `pytest`, `rustdoc`).
    #[arg(long, value_enum)]
    runner: JournalRunner,
    /// 64-char lowercase hex sub-block `content_key`.
    #[arg(long)]
    content_key: String,
    /// Optional `GOODFETCH_ORDER_SEED`.
    #[arg(long)]
    order_seed: Option<String>,
    /// Runner process exit status.
    #[arg(long)]
    exit_status: i32,
    /// Set when the runner terminated after `SIGTERM` graceful drain.
    #[arg(long)]
    interrupted: bool,
    /// Path to runner-emitted JUnit XML file for this attempt.
    #[arg(long)]
    junit: Option<PathBuf>,
    /// Optional TSV file (`<test_id>\t<pass|fail|skip>\t<duration_ms>`) for
    /// non-JUnit runners such as `rustdoc`.
    #[arg(long)]
    outcomes_file: Option<PathBuf>,
    /// Optional per-attempt `insta-refs.txt` to preserve.
    #[arg(long)]
    insta_refs: Option<PathBuf>,
    /// Optional per-attempt `test-records/` directory to preserve.
    #[arg(long)]
    test_records_dir: Option<PathBuf>,
    /// Optional per-attempt `docs-samples-counts/` directory to preserve.
    #[arg(long)]
    docs_samples_counts_dir: Option<PathBuf>,
    /// Optional Unix timestamp in seconds (defaults to wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Fail closed (exit status 1) if any test transitioned `FAIL -> PASS`.
    #[arg(long)]
    strict_resume: bool,
}

/// CLI arguments for `xtask gate journal merge-junit`.
#[derive(clap::Args)]
pub(crate) struct MergeJunitArguments {
    /// Shared gate records directory.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`).
    #[arg(long)]
    head: String,
    /// Full host fingerprint.
    #[arg(long)]
    host: String,
    /// Gate step name.
    #[arg(long)]
    step: String,
    /// Canonical logical sub-block ID.
    #[arg(long)]
    subblock: String,
    /// Test runner (`nextest`, `vitest`, `playwright`, `pytest`).
    #[arg(long, value_enum)]
    runner: JournalRunner,
    /// 64-char lowercase hex sub-block `content_key`.
    #[arg(long)]
    content_key: String,
    /// Destination immutable evidence directory (`<runner>.xml` + `manifest.json`).
    #[arg(long)]
    out_dir: PathBuf,
    /// Optional manifest `invocation_id` override.
    #[arg(long)]
    invocation_id: Option<String>,
    /// Optional manifest `chunk` label.
    #[arg(long)]
    chunk: Option<String>,
    /// Optional destination path for unioned `insta-refs.txt`.
    #[arg(long)]
    insta_refs_out: Option<PathBuf>,
    /// Optional destination directory for unioned `test-records/`.
    #[arg(long)]
    test_records_out: Option<PathBuf>,
    /// Optional destination directory for unioned `docs-samples-counts/`.
    #[arg(long)]
    docs_samples_counts_out: Option<PathBuf>,
}

/// High-level resume decision emitted by `xtask gate journal plan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResumeStatus {
    Fresh,
    PartialResume,
    AlreadyComplete,
}

/// Structured JSON output of `xtask gate journal plan`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ResumePlanJson {
    pub(crate) status: ResumeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) invalidation_reason: Option<String>,
    pub(crate) runner: JournalRunner,
    pub(crate) total_expected: usize,
    pub(crate) passed_count: usize,
    pub(crate) failed_count: usize,
    pub(crate) unrun_count: usize,
    pub(crate) remaining_count: usize,
    pub(crate) remaining: Vec<String>,
    pub(crate) mode: FilterMode,
    pub(crate) omit_quarantine_pattern: bool,
    pub(crate) batches: Vec<FilterBatch>,
    pub(crate) l1_promotion_allowed: bool,
    pub(crate) fail_to_pass_count: usize,
}

/// Entry point for `xtask gate journal {plan, record, merge-junit}`.
pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    match command {
        Command::Plan(arguments) => run_plan(&arguments, environment),
        Command::Record(arguments) => run_record(&arguments, environment),
        Command::MergeJunit(arguments) => run_merge_junit(&arguments, environment),
    }
}

fn load_plan_journal(
    arguments: &PlanArguments,
    environment: &Environment,
    records: PathBuf,
    id: &JournalKey,
    content_key: &ContentKey,
) -> Result<(Option<Journal>, Option<String>)> {
    if arguments.no_resume || environment.gate_cache.no_resume {
        return Ok((
            None,
            Some("--no-resume bypassed Level 2 journal".to_owned()),
        ));
    }
    let key = super::resolve_key(environment, arguments.key.as_deref(), false)?;
    let store = JournalStore::new(records);
    let now = current_unix_secs();
    Ok(
        match store.load_for_content_key(
            &key,
            id,
            content_key,
            arguments.order_seed.as_deref(),
            now,
        ) {
            JournalLoad::Valid(j) => (Some(j), None),
            JournalLoad::Missing => (None, None),
            JournalLoad::Stale(reason) => (None, Some(format!("stale: {reason}"))),
            JournalLoad::Invalid(reason) => (None, Some(format!("invalid: {reason}"))),
        },
    )
}

fn run_plan(arguments: &PlanArguments, environment: &Environment) -> Result<ExitCode> {
    let records = environment.path(&arguments.records);
    let subblock_id = SubblockId::parse(&arguments.subblock)?;
    let content_key = ContentKey::parse(&arguments.content_key)?;
    let id = JournalKey::new(
        &arguments.head,
        &arguments.host,
        &arguments.step,
        subblock_id,
    )?;

    let expected_path = environment.path(&arguments.expected_file);
    let expected = read_line_set(&expected_path)?;
    let vitest_locations = match arguments.vitest_meta.as_deref() {
        Some(path) => read_vitest_locations(&environment.path(path))?,
        None => BTreeMap::new(),
    };
    let mut quarantined = match arguments.quarantined_file.as_deref() {
        Some(path) => read_line_set(&environment.path(path))?,
        None => BTreeSet::new(),
    };
    if arguments.use_workspace_quarantine
        && let Some(suite_runner) = arguments.runner.to_suite_runner()
    {
        for entry in quarantine::read(&environment.root)? {
            if entry.runner == suite_runner {
                quarantined.insert(entry.test.as_str().to_owned());
            }
        }
    }

    let (journal_opt, invalidation_reason) =
        load_plan_journal(arguments, environment, records, &id, &content_key)?;

    let sets = compute_resume_sets(&expected, journal_opt.as_ref());
    let status = if sets.is_complete() && journal_opt.is_some() {
        ResumeStatus::AlreadyComplete
    } else if journal_opt.is_some() && !sets.passed.is_empty() {
        ResumeStatus::PartialResume
    } else {
        ResumeStatus::Fresh
    };

    let host_limits = Limits::of_host(environment.variables_bytes)?;
    let limits = Limits {
        argument: arguments.max_arg_bytes.unwrap_or(host_limits.argument),
        command: arguments.max_command_bytes.unwrap_or(host_limits.command),
    };
    let filter_dir = arguments.filter_dir.as_deref().map(|p| environment.path(p));

    let filter_plan = build_resume_filters(&FilterBuildContext {
        runner: arguments.runner,
        expected: &expected,
        passed: &sets.passed,
        remaining: &sets.remaining,
        quarantined: &quarantined,
        package: arguments.package.as_deref(),
        package_paths: &arguments.package_paths,
        vitest_locations: &vitest_locations,
        filter_dir: filter_dir.as_deref(),
        limits,
    })?;

    // Materialize any generated filter files into `--filter-dir`.
    for batch in &filter_plan.batches {
        if let (Some(path), Some(content)) = (&batch.filter_file, &batch.filter_file_content) {
            atomic_write_file(path, content.as_bytes())?;
        }
    }

    let fail_to_pass_count = journal_opt
        .as_ref()
        .map_or(0, |j| j.fail_to_pass_transitions().len());
    let l1_promotion_allowed = journal_opt
        .as_ref()
        .is_none_or(Journal::allows_l1_promotion);

    let report = ResumePlanJson {
        status,
        invalidation_reason,
        runner: arguments.runner,
        total_expected: expected.len(),
        passed_count: sets.passed.len(),
        failed_count: sets.failed.len(),
        unrun_count: sets.unrun.len(),
        remaining_count: sets.remaining.len(),
        remaining: sets.remaining,
        mode: filter_plan.mode,
        omit_quarantine_pattern: filter_plan.omit_quarantine_pattern,
        batches: filter_plan.batches,
        l1_promotion_allowed,
        fail_to_pass_count,
    };
    output::line(&serde_json::to_string(&report).context("serializing journal plan JSON")?);
    Ok(ExitCode::SUCCESS)
}

fn run_record(arguments: &RecordArguments, environment: &Environment) -> Result<ExitCode> {
    let records = environment.path(&arguments.records);
    let key = super::resolve_key(environment, arguments.key.as_deref(), true)?;
    let subblock_id = SubblockId::parse(&arguments.subblock)?;
    let content_key = ContentKey::parse(&arguments.content_key)?;
    let id = JournalKey::new(
        &arguments.head,
        &arguments.host,
        &arguments.step,
        subblock_id,
    )?;
    let at = arguments.now.unwrap_or_else(current_unix_secs);

    let junit_path = arguments.junit.as_deref().map(|p| environment.path(p));
    let source = match (&junit_path, arguments.outcomes_file.as_deref()) {
        (Some(path), None) => AttemptOutcomeSource::JunitFile(path.as_path()),
        (None, Some(path)) => {
            let outcomes = read_outcomes_tsv(&environment.path(path))?;
            AttemptOutcomeSource::ExplicitOutcomes(outcomes)
        }
        (Some(_), Some(_)) => {
            bail!("pass either `--junit` or `--outcomes-file`, not both")
        }
        (None, None) => {
            bail!("pass `--junit <path>` (or `--outcomes-file <path>` for rustdoc)")
        }
    };

    let insta_refs = arguments.insta_refs.as_deref().map(|p| environment.path(p));
    let test_records = arguments
        .test_records_dir
        .as_deref()
        .map(|p| environment.path(p));
    let docs_counts = arguments
        .docs_samples_counts_dir
        .as_deref()
        .map(|p| environment.path(p));

    let store = JournalStore::new(records);
    let report = store.record_attempt(
        &key,
        &RecordAttemptInput {
            id: &id,
            content_key: &content_key,
            tree: &arguments.tree,
            order_seed: arguments.order_seed.as_deref(),
            runner: arguments.runner,
            exit_status: arguments.exit_status,
            interrupted: arguments.interrupted,
            source,
            side_fragments: AttemptSideFragments {
                insta_refs: insta_refs.as_deref(),
                test_records_dir: test_records.as_deref(),
                docs_samples_counts_dir: docs_counts.as_deref(),
            },
            at,
        },
    )?;

    output::line(
        &serde_json::to_string(&report).context("serializing journal record report JSON")?,
    );
    if arguments.strict_resume && !report.fail_to_pass.is_empty() {
        output::error(&format!(
            "error[adr-0064-strict-resume] refusing {} FAIL -> PASS transition(s) on {}",
            report.fail_to_pass.len(),
            id.subblock_id
        ));
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_merge_junit(arguments: &MergeJunitArguments, environment: &Environment) -> Result<ExitCode> {
    ensure!(
        arguments.runner != JournalRunner::Rustdoc,
        "`merge-junit` does not apply to `rustdoc` (rustdoc emits no JUnit XML)"
    );
    let records = environment.path(&arguments.records);
    let key = super::resolve_key(environment, arguments.key.as_deref(), false)?;
    let subblock_id = SubblockId::parse(&arguments.subblock)?;
    let content_key = ContentKey::parse(&arguments.content_key)?;
    let id = JournalKey::new(
        &arguments.head,
        &arguments.host,
        &arguments.step,
        subblock_id,
    )?;
    let out_dir = environment.path(&arguments.out_dir);
    let insta_out = arguments
        .insta_refs_out
        .as_deref()
        .map(|p| environment.path(p));
    let test_records_out = arguments
        .test_records_out
        .as_deref()
        .map(|p| environment.path(p));
    let docs_counts_out = arguments
        .docs_samples_counts_out
        .as_deref()
        .map(|p| environment.path(p));

    let store = JournalStore::new(records);
    let report = store.merge_junit_into_evidence(
        &key,
        &MergeEvidenceInput {
            id: &id,
            content_key: &content_key,
            runner: arguments.runner,
            out_dir: &out_dir,
            invocation_id: arguments.invocation_id.as_deref(),
            chunk: arguments.chunk.as_deref(),
            insta_refs_out: insta_out.as_deref(),
            test_records_out: test_records_out.as_deref(),
            docs_samples_counts_out: docs_counts_out.as_deref(),
        },
    )?;

    output::line(
        &serde_json::to_string(&report).context("serializing journal merge-junit report JSON")?,
    );
    Ok(ExitCode::SUCCESS)
}

fn read_line_set(path: &Path) -> Result<BTreeSet<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading test ID list {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VitestMetaEntry {
    id: String,
    file: String,
    #[serde(default)]
    line: Option<u32>,
}

fn read_vitest_locations(path: &Path) -> Result<BTreeMap<String, VitestLocation>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading Vitest metadata {}", path.display()))?;
    if let Ok(map) = serde_json::from_str::<BTreeMap<String, VitestLocation>>(&raw) {
        return Ok(map);
    }
    let entries: Vec<VitestMetaEntry> = serde_json::from_str(&raw).with_context(|| {
        format!(
            "parsing Vitest metadata {} as map or array of {{id, file, line}}",
            path.display()
        )
    })?;
    let mut map = BTreeMap::new();
    for entry in entries {
        map.insert(
            entry.id,
            VitestLocation {
                file: entry.file,
                line: entry.line,
            },
        );
    }
    Ok(map)
}

fn read_outcomes_tsv(path: &Path) -> Result<Vec<RecordedTestOutcome>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading outcomes TSV {}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in raw
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
    {
        let fields: Vec<&str> = line.split('\t').collect();
        let [test_id, outcome, duration_ms] = fields.as_slice() else {
            bail!(
                "line {} of {} must be `<test_id>\\t<pass|fail|skip>\\t<duration_ms>`",
                idx + 1,
                path.display()
            );
        };
        validate_field("test_id", test_id)?;
        let outcome = TestOutcome::parse(outcome)?;
        let duration_ms: u64 = duration_ms.parse().with_context(|| {
            format!(
                "line {} of {} has invalid duration_ms {duration_ms:?}",
                idx + 1,
                path.display()
            )
        })?;
        out.push(RecordedTestOutcome {
            test_id: (*test_id).to_owned(),
            outcome,
            duration_ms,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const TREE: &str = "2222222222222222222222222222222222222222";
    const HOST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_HOST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn test_key() -> Key {
        Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec())
    }

    fn other_key() -> Key {
        Key::new(b"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_vec())
    }

    fn ckey(ch: char) -> ContentKey {
        ContentKey::parse(&ch.to_string().repeat(64)).unwrap()
    }

    fn sample_id(subblock: &str) -> JournalKey {
        JournalKey::new(HEAD, HOST, "t2-suite", SubblockId::parse(subblock).unwrap()).unwrap()
    }

    fn generous_limits() -> Limits {
        Limits {
            argument: 64 * 1024,
            command: 512 * 1024,
        }
    }

    #[test]
    fn journal_signing_domain_round_trip_and_tamper_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let key = test_key();
        let id = sample_id("nextest:goodfetch-engine");
        assert_eq!(
            id.signing_domain(),
            format!("journal-v1:{HEAD}--aaaaaaaaaaaaaaaa:t2-suite:nextest:goodfetch-engine")
        );

        let junit_path = dir.path().join("run1.xml");
        std::fs::write(
            &junit_path,
            r#"<testsuites tests="2" failures="1">
  <testsuite name="goodfetch-engine::it" tests="2" failures="1">
    <testcase classname="goodfetch-engine::it" name="a::ok" time="0.1"/>
    <testcase classname="goodfetch-engine::it" name="a::bad" time="0.2"><failure message="boom">err</failure></testcase>
  </testsuite>
</testsuites>"#,
        )
        .unwrap();

        let report = store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &id,
                    content_key: &ckey('1'),
                    tree: TREE,
                    order_seed: Some("seed-42"),
                    runner: JournalRunner::Nextest,
                    exit_status: 100,
                    interrupted: false,
                    source: AttemptOutcomeSource::JunitFile(&junit_path),
                    side_fragments: AttemptSideFragments::default(),
                    at: 1_800_000_001,
                },
            )
            .unwrap();
        assert_eq!(report.attempt_n, 1);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert!(!report.l1_promotion_allowed);

        // Valid load on matching content_key & order_seed.
        let loaded =
            match store.load_for_content_key(&key, &id, &ckey('1'), Some("seed-42"), 1_800_000_010)
            {
                JournalLoad::Valid(j) => j,
                other => panic!("expected valid journal, got {other:?}"),
            };
        assert_eq!(loaded.attempts.len(), 1);
        assert_eq!(loaded.tests.len(), 2);

        // Stale on content_key change, order_seed change, or exceeding 24h MAX_AGE.
        assert!(matches!(
            store.load_for_content_key(&key, &id, &ckey('2'), Some("seed-42"), 1_800_000_010),
            JournalLoad::Stale(_)
        ));
        assert!(matches!(
            store.load_for_content_key(&key, &id, &ckey('1'), None, 1_800_000_010),
            JournalLoad::Stale(_)
        ));
        assert!(matches!(
            store.load_for_content_key(
                &key,
                &id,
                &ckey('1'),
                Some("seed-42"),
                1_800_000_001 + super::super::plan::MAX_AGE + 1
            ),
            JournalLoad::Stale(_)
        ));

        // Foreign key fails closed.
        assert!(matches!(
            store.load_for_content_key(
                &other_key(),
                &id,
                &ckey('1'),
                Some("seed-42"),
                1_800_000_010
            ),
            JournalLoad::Invalid(_)
        ));

        // Foreign subblock / domain replay fails closed.
        let other_id = sample_id("nextest:goodfetch-page");
        let raw = std::fs::read_to_string(store.journal_path(&id)).unwrap();
        assert!(parse_journal(&raw, &key, &other_id).is_err());

        // Flipping `fail` -> `pass` in the journal file fails HMAC verification.
        let tampered = raw.replace("\tfail\t", "\tpass\t");
        std::fs::write(store.journal_path(&id), tampered).unwrap();
        assert!(matches!(
            store.load_for_content_key(&key, &id, &ckey('1'), Some("seed-42"), 1_800_000_010),
            JournalLoad::Invalid(_)
        ));

        // Truncated line fails closed.
        let truncated = &raw[..raw.len() - 10];
        std::fs::write(store.journal_path(&id), truncated).unwrap();
        assert!(store.read_strict(&key, &id).is_err());
    }

    #[test]
    fn compute_resume_sets_never_skips_failed_or_skipped_tests() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let key = test_key();
        let id = sample_id("nextest:goodfetch-engine");
        let junit_path = dir.path().join("a1.xml");
        std::fs::write(
            &junit_path,
            r#"<testsuites tests="3" failures="1">
  <testsuite name="goodfetch-engine::it" tests="3" failures="1">
    <testcase classname="goodfetch-engine::it" name="t::pass" time="0.1"/>
    <testcase classname="goodfetch-engine::it" name="t::fail" time="0.2"><failure message="x">y</failure></testcase>
    <testcase classname="goodfetch-engine::it" name="t::skip" time="0.0"><skipped/></testcase>
  </testsuite>
</testsuites>"#,
        )
        .unwrap();
        store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &id,
                    content_key: &ckey('a'),
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Nextest,
                    exit_status: 100,
                    interrupted: true,
                    source: AttemptOutcomeSource::JunitFile(&junit_path),
                    side_fragments: AttemptSideFragments::default(),
                    at: 100,
                },
            )
            .unwrap();
        let journal = store.read_strict(&key, &id).unwrap();
        let expected: BTreeSet<String> = [
            "goodfetch-engine::it t::pass",
            "goodfetch-engine::it t::fail",
            "goodfetch-engine::it t::skip",
            "goodfetch-engine::it t::unrun",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        let sets = compute_resume_sets(&expected, Some(&journal));
        assert_eq!(sets.passed.len(), 1);
        assert!(sets.passed.contains("goodfetch-engine::it t::pass"));
        assert_eq!(sets.failed.len(), 1);
        assert!(sets.failed.contains("goodfetch-engine::it t::fail"));
        assert_eq!(sets.unrun.len(), 2);
        assert_eq!(
            sets.remaining,
            vec![
                "goodfetch-engine::it t::fail".to_owned(),
                "goodfetch-engine::it t::skip".to_owned(),
                "goodfetch-engine::it t::unrun".to_owned(),
            ]
        );
        assert!(!sets.is_complete());
    }

    #[test]
    fn nextest_filters_choose_include_or_exclude_and_fallback_from_not_under_tight_limits() {
        let passed: BTreeSet<String> = ["goodfetch-engine::it t::p1"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let remaining = vec![
            "goodfetch-engine::it t::r1".to_owned(),
            "goodfetch-engine::it t::r2".to_owned(),
            "goodfetch-engine::it t::r3".to_owned(),
        ];

        // |R| > |P| with package -> concise `package(=...) & not (...)`.
        let exclude = build_nextest_filters(
            &remaining,
            &passed,
            Some("goodfetch-engine"),
            None,
            generous_limits(),
        )
        .unwrap();
        assert_eq!(exclude.mode, FilterMode::NextestExclude);
        assert_eq!(exclude.batches.len(), 1);
        assert_eq!(
            exclude.batches[0].args,
            vec![
                "--filterset=package(=goodfetch-engine) & not ((binary_id(=goodfetch-engine::it) & test(=t::p1)))"
            ]
        );

        // When `not(...)` exceeds single-argument limit, falls back to batched
        // include mode rather than illegally splitting `not(...)`.
        let single_clause_len =
            "--filterset=(binary_id(=goodfetch-engine::it) & test(=t::r1))".len();
        let tight = Limits {
            argument: single_clause_len + 2,
            command: footprint("--filterset=(binary_id(=goodfetch-engine::it) & test(=t::r1))") + 4,
        };
        let fallback =
            build_nextest_filters(&remaining, &passed, Some("goodfetch-engine"), None, tight)
                .unwrap();
        assert_eq!(fallback.mode, FilterMode::NextestInclude);
        assert_eq!(fallback.batches.len(), 3);
        for batch in &fallback.batches {
            for arg in &batch.args {
                assert!(arg.len() <= tight.argument);
            }
            let total_fp: usize = batch.args.iter().map(|a| footprint(a)).sum();
            assert!(total_fp <= tight.command);
        }
    }

    #[test]
    fn vitest_filters_support_file_line_and_anchored_regex_and_refuse_quarantined_overlap() {
        let remaining = vec!["suite > alpha".to_owned(), "suite > beta".to_owned()];
        let expected: BTreeSet<String> = ["suite > alpha", "suite > beta", "suite > passed"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut locations = BTreeMap::new();
        locations.insert(
            "suite > alpha".to_owned(),
            VitestLocation {
                file: "sdks/typescript/collie/src/a.test.ts".to_owned(),
                line: Some(12),
            },
        );
        locations.insert(
            "suite > beta".to_owned(),
            VitestLocation {
                file: "sdks/typescript/collie/src/b.test.ts".to_owned(),
                line: Some(34),
            },
        );
        locations.insert(
            "suite > passed".to_owned(),
            VitestLocation {
                file: "sdks/typescript/collie/src/a.test.ts".to_owned(),
                line: Some(90),
            },
        );
        let quarantined = BTreeSet::new();

        // Unambiguous file:line -> VitestFileLine mode.
        let fl = build_vitest_filters(
            &remaining,
            &expected,
            &locations,
            &quarantined,
            generous_limits(),
        )
        .unwrap();
        assert_eq!(fl.mode, FilterMode::VitestFileLine);
        assert!(!fl.omit_quarantine_pattern);
        assert_eq!(
            fl.batches[0].args,
            vec![
                "--experimental.preParse",
                "sdks/typescript/collie/src/a.test.ts:12",
                "sdks/typescript/collie/src/b.test.ts:34",
            ]
        );

        // Shared line with a passed test (test.each collision) -> falls back to
        // anchored `--testNamePattern` + unique files, setting `omit_quarantine_pattern = true`.
        locations.get_mut("suite > passed").unwrap().line = Some(12);
        let regex = build_vitest_filters(
            &remaining,
            &expected,
            &locations,
            &quarantined,
            generous_limits(),
        )
        .unwrap();
        assert_eq!(regex.mode, FilterMode::VitestNamePattern);
        assert!(regex.omit_quarantine_pattern);
        assert_eq!(regex.batches.len(), 1);
        assert_eq!(
            regex.batches[0].args,
            vec![
                "sdks/typescript/collie/src/a.test.ts",
                "sdks/typescript/collie/src/b.test.ts",
                "--experimental.preParse",
                "--testNamePattern=^(?:suite > alpha|suite > beta)$",
            ]
        );

        // Tight command limit splits into 2 batches.
        let one_file_fp = footprint("sdks/typescript/collie/src/a.test.ts");
        let pre_parse_fp = footprint("--experimental.preParse");
        let one_pat_fp = footprint("--testNamePattern=^(?:suite > alpha)$");
        let tight = Limits {
            argument: 128,
            command: one_file_fp + pre_parse_fp + one_pat_fp + 4,
        };
        let split =
            build_vitest_filters(&remaining, &expected, &locations, &quarantined, tight).unwrap();
        assert_eq!(split.batches.len(), 2);

        // Quarantined test in remaining MUST fail closed.
        let bad_q: BTreeSet<String> = ["suite > alpha".to_owned()].into_iter().collect();
        let err =
            build_vitest_filters(&remaining, &expected, &locations, &bad_q, generous_limits())
                .unwrap_err();
        assert!(err.to_string().contains("quarantined"), "{err}");
    }

    #[test]
    fn playwright_filters_use_test_list_and_fallback_to_grep_on_prefix_collision() {
        let dir = tempfile::tempdir().unwrap();
        let remaining = vec![
            "e2e/home.spec.ts › Home › renders".to_owned(),
            "e2e/nav.spec.ts › Nav › clicks".to_owned(),
        ];
        let passed: BTreeSet<String> = ["e2e/home.spec.ts › Home › footer".to_owned()]
            .into_iter()
            .collect();

        let plan =
            build_playwright_filters(&remaining, &passed, Some(dir.path()), generous_limits())
                .unwrap();
        assert_eq!(plan.mode, FilterMode::PlaywrightTestList);
        assert!(!plan.omit_quarantine_pattern);
        assert_eq!(plan.batches.len(), 1);
        assert_eq!(
            plan.batches[0].filter_file.as_deref(),
            Some(dir.path().join("playwright-resume.list").as_path())
        );
        assert_eq!(
            plan.batches[0].filter_file_content.as_deref(),
            Some("e2e/home.spec.ts › Home › renders\ne2e/nav.spec.ts › Nav › clicks\n")
        );

        // Prefix collision with a passed test -> automatic fallback to `--grep` + files.
        let colliding_passed: BTreeSet<String> =
            ["e2e/home.spec.ts › Home › renders › nested".to_owned()]
                .into_iter()
                .collect();
        let fallback = build_playwright_filters(
            &remaining,
            &colliding_passed,
            Some(dir.path()),
            generous_limits(),
        )
        .unwrap();
        assert_eq!(fallback.mode, FilterMode::PlaywrightGrep);
        assert!(
            fallback.batches[0]
                .args
                .iter()
                .any(|a| a.starts_with("--grep="))
        );
        assert!(
            fallback.batches[0]
                .args
                .iter()
                .any(|a| a == "e2e/home.spec.ts")
        );
    }

    #[test]
    fn pytest_filters_support_argsfile_deselect_and_batched_nodeids() {
        let dir = tempfile::tempdir().unwrap();
        let remaining = vec![
            "sdks/python/collie/tests/test_a.py::test_1".to_owned(),
            "sdks/python/collie/tests/test_a.py::test_2".to_owned(),
            "sdks/python/collie/tests/test_a.py::test_3".to_owned(),
        ];
        let passed: BTreeSet<String> = ["sdks/python/collie/tests/test_a.py::test_0".to_owned()]
            .into_iter()
            .collect();
        let pkg_paths = vec!["sdks/python/collie".to_owned()];

        // With filter_dir and |R| > |P| -> @argsfile containing pkg_paths + --deselect.
        let at_file = build_pytest_filters(
            &remaining,
            &passed,
            &pkg_paths,
            Some(dir.path()),
            generous_limits(),
        )
        .unwrap();
        assert_eq!(at_file.mode, FilterMode::PytestArgsFile);
        assert_eq!(at_file.batches.len(), 1);
        assert!(at_file.batches[0].args[0].starts_with('@'));
        assert_eq!(
            at_file.batches[0].filter_file_content.as_deref(),
            Some("sdks/python/collie\n--deselect=sdks/python/collie/tests/test_a.py::test_0\n")
        );

        // Without filter_dir and |R| > |P| -> inline --deselect.
        let inline_deselect =
            build_pytest_filters(&remaining, &passed, &pkg_paths, None, generous_limits()).unwrap();
        assert_eq!(inline_deselect.mode, FilterMode::PytestDeselect);
        assert_eq!(
            inline_deselect.batches[0].args,
            vec![
                "sdks/python/collie",
                "--deselect=sdks/python/collie/tests/test_a.py::test_0",
            ]
        );

        // Tight command limit forcing fallback from --deselect to batched node IDs.
        let single_node_fp = footprint(&remaining[0]);
        let tight = Limits {
            argument: 128,
            command: single_node_fp + 2,
        };
        let batched = build_pytest_filters(&remaining, &passed, &pkg_paths, None, tight).unwrap();
        assert_eq!(batched.mode, FilterMode::PytestNodeIds);
        assert_eq!(batched.batches.len(), 3);
    }

    #[test]
    fn rustdoc_filters_parse_listing_and_batch_exact_names_within_limits() {
        let listed = parse_rustdoc_list_output(
            "src/lib.rs - Foo::a (line 10): test\nsrc/lib.rs - Foo::b (line 20): test\n\n2 tests, 0 benchmarks\n",
        );
        assert_eq!(
            listed,
            vec![
                "src/lib.rs - Foo::a (line 10)".to_owned(),
                "src/lib.rs - Foo::b (line 20)".to_owned(),
            ]
        );

        let overhead = footprint("test")
            + footprint("-p")
            + footprint("goodfetch-engine")
            + footprint("--doc")
            + footprint("--")
            + footprint("--exact");
        let tight = Limits {
            argument: 64,
            command: overhead + footprint(&listed[0]) + 2,
        };
        let plan = build_rustdoc_filters(&listed, Some("goodfetch-engine"), tight).unwrap();
        assert_eq!(plan.mode, FilterMode::RustdocExact);
        assert_eq!(plan.batches.len(), 2);
        assert_eq!(
            plan.batches[0].args,
            vec!["--exact", "src/lib.rs - Foo::a (line 10)"]
        );
        assert_eq!(
            plan.batches[1].args,
            vec!["--exact", "src/lib.rs - Foo::b (line 20)"]
        );
    }

    #[test]
    fn pure_unrun_resumed_pass_allows_l1_promotion_without_audit() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let key = test_key();
        let unrun_id = sample_id("nextest:crate-clean");
        let a1_clean = dir.path().join("clean1.xml");
        let a2_clean = dir.path().join("clean2.xml");
        std::fs::write(
            &a1_clean,
            r#"<testsuites tests="1"><testsuite name="crate-clean::it"><testcase classname="crate-clean::it" name="t1" time="0.1"/></testsuite></testsuites>"#,
        )
        .unwrap();
        std::fs::write(
            &a2_clean,
            r#"<testsuites tests="1"><testsuite name="crate-clean::it"><testcase classname="crate-clean::it" name="t2" time="0.1"/></testsuite></testsuites>"#,
        )
        .unwrap();
        store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &unrun_id,
                    content_key: &ckey('1'),
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Nextest,
                    exit_status: 143,
                    interrupted: true,
                    source: AttemptOutcomeSource::JunitFile(&a1_clean),
                    side_fragments: AttemptSideFragments::default(),
                    at: 100,
                },
            )
            .unwrap();
        let r2_clean = store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &unrun_id,
                    content_key: &ckey('1'),
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Nextest,
                    exit_status: 0,
                    interrupted: false,
                    source: AttemptOutcomeSource::JunitFile(&a2_clean),
                    side_fragments: AttemptSideFragments::default(),
                    at: 110,
                },
            )
            .unwrap();
        assert_eq!(r2_clean.fail_to_pass, []);
        assert!(r2_clean.l1_promotion_allowed);
        let clean_journal = store.read_strict(&key, &unrun_id).unwrap();
        assert_eq!(
            l1_promotion_decision(&clean_journal),
            L1PromotionDecision::Allowed
        );
        assert!(check_l1_promotion_allowed(&clean_journal).is_ok());
    }

    #[test]
    fn fail_to_pass_writes_signed_resume_audit_blocks_l1_and_detects_xml_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let key = test_key();
        let flaky_id = sample_id("nextest:crate-flaky");
        let f1 = dir.path().join("f1.xml");
        let f2 = dir.path().join("f2.xml");
        std::fs::write(
            &f1,
            r#"<testsuites tests="2" failures="1"><testsuite name="crate-flaky::it">
  <testcase classname="crate-flaky::it" name="ok" time="0.1"/>
  <testcase classname="crate-flaky::it" name="race" time="0.2"><failure message="race">lost</failure></testcase>
</testsuite></testsuites>"#,
        )
        .unwrap();
        std::fs::write(
            &f2,
            r#"<testsuites tests="1" failures="0"><testsuite name="crate-flaky::it">
  <testcase classname="crate-flaky::it" name="race" time="0.1"/>
</testsuite></testsuites>"#,
        )
        .unwrap();

        for (exit_status, path, at) in [(100, &f1, 200), (0, &f2, 210)] {
            let rep = store
                .record_attempt(
                    &key,
                    &RecordAttemptInput {
                        id: &flaky_id,
                        content_key: &ckey('2'),
                        tree: TREE,
                        order_seed: None,
                        runner: JournalRunner::Nextest,
                        exit_status,
                        interrupted: false,
                        source: AttemptOutcomeSource::JunitFile(path),
                        side_fragments: AttemptSideFragments::default(),
                        at,
                    },
                )
                .unwrap();
            assert!(!rep.l1_promotion_allowed);
            if exit_status == 0 {
                assert_eq!(rep.fail_to_pass.len(), 1);
                assert_eq!(rep.fail_to_pass[0].test_id, "crate-flaky::it race");
                assert_eq!(rep.fail_to_pass[0].prev_attempt, 1);
                assert_eq!(rep.fail_to_pass[0].curr_attempt, 2);
            }
        }

        let flaky_journal = store.read_strict(&key, &flaky_id).unwrap();
        assert!(matches!(
            l1_promotion_decision(&flaky_journal),
            L1PromotionDecision::BlockedFailToPass { .. }
        ));
        assert!(check_l1_promotion_allowed(&flaky_journal).is_err());

        assert!(store.resume_audit_path().is_file());
        let audit = read_resume_audit(dir.path(), &key).unwrap();
        assert_eq!(audit.len(), 1);
        assert!(audit[0].warning_line().starts_with(
            "warning[adr-0064-resume-fail-to-pass] step=t2-suite subblock=nextest:crate-flaky runner=nextest test=crate-flaky::it race"
        ));
        assert!(
            format_resume_audit_commit_note(&audit)
                .unwrap()
                .contains("Resumed FAIL->PASS audit (ADR 0064):")
        );
        assert!(read_resume_audit(dir.path(), &other_key()).is_err());

        let out_dir = dir.path().join("merged-evidence");
        assert_flaky_merge_and_tamper_detection(&store, &key, &flaky_id, &out_dir);
    }

    fn assert_flaky_merge_and_tamper_detection(
        store: &JournalStore,
        key: &Key,
        flaky_id: &JournalKey,
        out_dir: &Path,
    ) {
        let key2 = ckey('2');
        let run_merge = |dest: &Path| {
            store.merge_junit_into_evidence(
                key,
                &MergeEvidenceInput {
                    id: flaky_id,
                    content_key: &key2,
                    runner: JournalRunner::Nextest,
                    out_dir: dest,
                    invocation_id: None,
                    chunk: None,
                    insta_refs_out: None,
                    test_records_out: None,
                    docs_samples_counts_out: None,
                },
            )
        };
        let merged = run_merge(out_dir).unwrap();
        assert_eq!(merged.total_tests, 2);
        assert_eq!(merged.failures, 0);
        assert_eq!(merged.raw_failure_count, 1);
        assert!(!merged.l1_promotion_allowed);
        let raw_a1 = std::fs::read_to_string(&merged.raw_attempt_junits[0]).unwrap();
        assert!(raw_a1.contains("<failure"), "{raw_a1}");

        std::fs::write(&merged.raw_attempt_junits[0], "<testsuites tests=\"0\"/>").unwrap();
        let after_tamper = out_dir.with_file_name("merged-after-tamper");
        let err = run_merge(&after_tamper).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");

        let other_host_id = JournalKey::new(
            HEAD,
            OTHER_HOST,
            "t2-suite",
            SubblockId::parse("nextest:crate-flaky").unwrap(),
        )
        .unwrap();
        assert_ne!(
            store.journal_path(flaky_id),
            store.journal_path(&other_host_id)
        );
    }

    #[test]
    fn mixed_located_and_unlocated_vitest_and_playwright_batches_never_skip_unlocated() {
        let remaining = vec!["suite > located".to_owned(), "suite > unlocated".to_owned()];
        let expected: BTreeSet<String> = remaining.iter().cloned().collect();
        let mut locations = BTreeMap::new();
        locations.insert(
            "suite > located".to_owned(),
            VitestLocation {
                file: "src/a.test.ts".to_owned(),
                line: None,
            },
        );
        let vitest = build_vitest_filters(
            &remaining,
            &expected,
            &locations,
            &BTreeSet::new(),
            generous_limits(),
        )
        .unwrap();
        assert_eq!(vitest.mode, FilterMode::VitestNamePattern);
        assert_eq!(vitest.batches.len(), 2);
        // Batch containing `suite > unlocated` MUST NOT pass positional file `src/a.test.ts`.
        let unlocated_batch = vitest
            .batches
            .iter()
            .find(|b| b.args.iter().any(|a| a.contains("unlocated")))
            .expect("unlocated test must appear in a batch");
        assert!(
            !unlocated_batch.args.iter().any(|a| a == "src/a.test.ts"),
            "unlocated Vitest batch must omit positional file args: {:?}",
            unlocated_batch.args
        );

        let pw_remaining = vec![
            "e2e/a.spec.ts › Suite › located".to_owned(),
            "[chromium] › e2e/b.spec.ts › Suite › unlocated".to_owned(),
        ];
        let pw = build_playwright_filters(&pw_remaining, &BTreeSet::new(), None, generous_limits())
            .unwrap();
        assert_eq!(pw.mode, FilterMode::PlaywrightGrep);
        assert_eq!(pw.batches.len(), 2);
        let pw_unlocated = pw
            .batches
            .iter()
            .find(|b| b.args.iter().any(|a| a.contains("unlocated")))
            .expect("unlocated Playwright test must appear in a batch");
        assert!(
            !pw_unlocated.args.iter().any(|a| a == "e2e/a.spec.ts"),
            "unlocated Playwright batch must omit positional spec file args: {:?}",
            pw_unlocated.args
        );
    }

    #[test]
    fn merged_evidence_preserves_nonzero_exit_and_interrupted_and_sums_docs_samples_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let store = JournalStore::new(tmp.path().join("records"));
        let key = test_key();
        let id = JournalKey::new(
            HEAD,
            HOST,
            "t2-suite",
            SubblockId::parse("vitest:sdks/typescript/collie").unwrap(),
        )
        .unwrap();
        let ck = ckey('5');

        for (n, test_name, count, run_id, exit_status, interrupted) in [
            (1_u32, "t1", 3, "run-1", 0, true),
            (2_u32, "t2", 4, "run-2", 137, false),
        ] {
            let xml = tmp.path().join(format!("a{n}.xml"));
            std::fs::write(
                &xml,
                format!(
                    r#"<testsuites><testsuite name="s" tests="1" failures="0" errors="0"><testcase classname="s" name="{test_name}" time="0.1"/></testsuite></testsuites>"#
                ),
            )
            .unwrap();
            let counts = tmp.path().join(format!("counts{n}"));
            std::fs::create_dir_all(&counts).unwrap();
            std::fs::write(
                counts.join("vitest-collie.json"),
                format!(
                    r#"{{"runner":"vitest","product":"collie","count":{count},"run_id":"{run_id}"}}"#
                ),
            )
            .unwrap();
            store
                .record_attempt(
                    &key,
                    &RecordAttemptInput {
                        id: &id,
                        content_key: &ck,
                        tree: TREE,
                        order_seed: None,
                        runner: JournalRunner::Vitest,
                        at: u64::from(n) * 100,
                        exit_status,
                        interrupted,
                        source: AttemptOutcomeSource::JunitFile(&xml),
                        side_fragments: AttemptSideFragments {
                            insta_refs: None,
                            test_records_dir: None,
                            docs_samples_counts_dir: Some(&counts),
                        },
                    },
                )
                .unwrap();
        }

        let out_dir = tmp.path().join("merged-ev");
        let counts_out = tmp.path().join("merged-counts");
        let merged = store
            .merge_junit_into_evidence(
                &key,
                &MergeEvidenceInput {
                    id: &id,
                    content_key: &ck,
                    runner: JournalRunner::Vitest,
                    out_dir: &out_dir,
                    invocation_id: None,
                    chunk: None,
                    insta_refs_out: None,
                    test_records_out: None,
                    docs_samples_counts_out: Some(&counts_out),
                },
            )
            .unwrap();
        assert_eq!(merged.failures, 0);
        let manifest: EvidenceManifest =
            serde_json::from_str(&std::fs::read_to_string(&merged.manifest_path).unwrap()).unwrap();
        assert_eq!(
            manifest.exit_status, 137,
            "non-zero final attempt exit_status must not be masked as 0"
        );
        let summed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(counts_out.join("vitest-collie.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            summed["count"], 7,
            "docs-samples-counts must sum across resumed attempts (3 + 4 = 7)"
        );
        assert_eq!(summed["run_id"], "run-2");
    }

    #[cfg(unix)]
    #[test]
    fn union_side_fragments_rejects_symlinked_attempt_side_fragment() {
        let tmp = tempfile::tempdir().unwrap();
        let store = JournalStore::new(tmp.path().join("records"));
        let key = test_key();
        let id = JournalKey::new(
            HEAD,
            HOST,
            "t2-suite",
            SubblockId::parse("nextest:crate-sym").unwrap(),
        )
        .unwrap();
        let ck = ckey('6');
        let xml1 = tmp.path().join("a1.xml");
        std::fs::write(
            &xml1,
            r#"<testsuites><testsuite name="s" tests="1" failures="0" errors="0"><testcase classname="s" name="t1" time="0.1"/></testsuite></testsuites>"#,
        )
        .unwrap();
        store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &id,
                    content_key: &ck,
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Nextest,
                    at: 100,
                    exit_status: 0,
                    interrupted: false,
                    source: AttemptOutcomeSource::JunitFile(&xml1),
                    side_fragments: AttemptSideFragments::default(),
                },
            )
            .unwrap();

        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "crates/secret/a.snap\n").unwrap();
        let symlink_src = store.attempts_dir(&id).join("attempt-1.insta-refs.txt");
        std::os::unix::fs::symlink(&outside, &symlink_src).unwrap();

        let err = store
            .merge_junit_into_evidence(
                &key,
                &MergeEvidenceInput {
                    id: &id,
                    content_key: &ck,
                    runner: JournalRunner::Nextest,
                    out_dir: &tmp.path().join("ev-out"),
                    invocation_id: None,
                    chunk: None,
                    insta_refs_out: Some(&tmp.path().join("insta-out.txt")),
                    test_records_out: None,
                    docs_samples_counts_out: None,
                },
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink"),
            "symlinked top-level side fragment must be rejected, got: {err:#}"
        );
    }

    #[test]
    fn compute_resume_sets_refuses_complete_on_unexpected_failure_or_unexplained_nonzero() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let key = test_key();

        // Case 1: latest failure outside `expected` prevents `Complete`.
        let id1 = sample_id("vitest:pkg-a");
        let xml1 = dir.path().join("u1.xml");
        std::fs::write(
            &xml1,
            r#"<testsuites tests="2" failures="1">
  <testsuite name="pkg-a/a.test.ts" tests="1" failures="0">
    <testcase classname="pkg-a/a.test.ts" name="ok" time="0.1"/>
  </testsuite>
  <testsuite name="vitest unhandled errors" tests="1" failures="1">
    <testcase classname="vitest unhandled errors" name="unhandled" time="0.0"><failure message="boom">boom</failure></testcase>
  </testsuite>
</testsuites>"#,
        )
        .unwrap();
        store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &id1,
                    content_key: &ckey('c'),
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Vitest,
                    exit_status: 1,
                    interrupted: false,
                    source: AttemptOutcomeSource::JunitFile(&xml1),
                    side_fragments: AttemptSideFragments::default(),
                    at: 100,
                },
            )
            .unwrap();
        let j1 = store.read_strict(&key, &id1).unwrap();
        let expected: BTreeSet<String> = ["ok".to_owned()].into_iter().collect();
        let sets1 = compute_resume_sets(&expected, Some(&j1));
        assert!(sets1.unexpected_failed.contains("unhandled"));
        assert!(!sets1.is_complete());

        // Case 2: unexplained non-interrupted non-zero attempt prevents `Complete`.
        let id2 = sample_id("nextest:pkg-b");
        let xml2 = dir.path().join("u2.xml");
        std::fs::write(
            &xml2,
            r#"<testsuites tests="1" failures="0">
  <testsuite name="pkg-b::unit" tests="1" failures="0">
    <testcase classname="pkg-b::unit" name="t1" time="0.1"/>
  </testsuite>
</testsuites>"#,
        )
        .unwrap();
        store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &id2,
                    content_key: &ckey('d'),
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Nextest,
                    exit_status: 101,
                    interrupted: false,
                    source: AttemptOutcomeSource::JunitFile(&xml2),
                    side_fragments: AttemptSideFragments::default(),
                    at: 100,
                },
            )
            .unwrap();
        let j2 = store.read_strict(&key, &id2).unwrap();
        let expected2: BTreeSet<String> = ["pkg-b::unit t1".to_owned()].into_iter().collect();
        let sets2 = compute_resume_sets(&expected2, Some(&j2));
        assert!(sets2.blocked_by_unexplained_non_zero);
        assert!(!sets2.is_complete());
    }

    #[test]
    fn record_attempt_and_merge_fail_closed_on_suite_level_failure_with_zero_cases_and_exit_zero() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let key = test_key();
        let id = sample_id("pytest:pkg-s");
        let ck = ckey('9');
        let xml_path = dir.path().join("suite-fail.xml");
        std::fs::write(
            &xml_path,
            r#"<testsuites tests="0" failures="1" errors="0"><testsuite name="pytest" tests="0" failures="1" errors="0"/></testsuites>"#,
        )
        .unwrap();

        let report = store
            .record_attempt(
                &key,
                &RecordAttemptInput {
                    id: &id,
                    content_key: &ck,
                    tree: TREE,
                    order_seed: None,
                    runner: JournalRunner::Pytest,
                    exit_status: 0,
                    interrupted: false,
                    source: AttemptOutcomeSource::JunitFile(&xml_path),
                    side_fragments: AttemptSideFragments::default(),
                    at: 100,
                },
            )
            .unwrap();
        assert!(!report.l1_promotion_allowed);

        let journal = store.read_strict(&key, &id).unwrap();
        assert_ne!(
            journal.attempts[0].exit_status, 0,
            "suite-level failure must never record exit_status=0"
        );
        assert!(store.journal_has_empty_expected_blocker(&id, &journal));

        let ev_out = dir.path().join("merged-ev");
        let merge_report = store
            .merge_junit_into_evidence(
                &key,
                &MergeEvidenceInput {
                    id: &id,
                    content_key: &ck,
                    runner: JournalRunner::Pytest,
                    out_dir: &ev_out,
                    invocation_id: None,
                    chunk: None,
                    insta_refs_out: None,
                    test_records_out: None,
                    docs_samples_counts_out: None,
                },
            )
            .unwrap();
        assert_eq!(merge_report.failures, 1);
        assert!(!merge_report.l1_promotion_allowed);
        let manifest = crate::junit::manifest::read_manifest(&ev_out).unwrap();
        assert_ne!(manifest.exit_status, 0);
        assert_ne!(manifest.runners[0].exit_status, 0);
    }
}
