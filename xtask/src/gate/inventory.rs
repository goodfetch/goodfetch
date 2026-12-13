//! Active fail-closed test inventory guard (`E6`, #4308): compares expected test
//! identifiers from each runner's test listing (`runners::listing`) against
//! observed executed test cases in immutable per-invocation evidence manifests
//! (`E1`) per `(runner, member)` unit across nextest, Vitest, Playwright, and
//! pytest.
//!
//! Fails closed whenever a planned unit executes zero tests unexpectedly, when
//! observed JUnit test counts or identities disagree with the expected listing,
//! or when an evidence manifest or required runner listing is unreadable.
//! Legitimate zero-expected scopes pass cleanly without false positives.
//!
//! Size: one concern, expected-vs-observed test inventory comparison, runner
//! scoping, and live-listing fallback for all four test runners.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use serde::Serialize;

use super::plan::UNOWNED;
use crate::affected::{Kind, WorkspaceMembers, strip_runner_prefix};
use crate::environment::Environment;
use crate::junit::{self, Ending, manifest::EvidenceManifest};
use crate::runners::{
    Runner,
    listing::{self, Listed, Location},
};
use crate::{output, quarantine};

const MAX_DISPLAYED_IDS: usize = 20;

/// A single `(runner, member)` test inventory unit (`E5`/`E6`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct UnitKey {
    pub(crate) runner: &'static str,
    pub(crate) member: String,
}

impl UnitKey {
    pub(crate) fn new(runner: Runner, member: impl Into<String>) -> Self {
        Self {
            runner: runner.name(),
            member: strip_runner_prefix(&member.into()).to_owned(),
        }
    }
}

/// Active inventory classification for one planned `(runner, member)` unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DiscrepancyKind {
    /// Expected == 0 with 0 observed, or every expected test ID was accounted
    /// for with at least one executed test and no unmatched observed IDs.
    Ok,
    /// Runner listing predicted >0 tests, but JUnit recorded 0 executed cases.
    ZeroTestsExecuted,
    /// Runner listing predicted >0 tests, some executed, and one or more listed
    /// test IDs were missing from JUnit output.
    MissingTests,
    /// JUnit recorded one or more test IDs absent from the runner listing.
    UnmatchedTests,
    /// Both missing listed IDs and unmatched observed IDs occurred.
    IdentityMismatch,
}

impl DiscrepancyKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::ZeroTestsExecuted => "zero-tests-executed",
            Self::MissingTests => "missing-tests",
            Self::UnmatchedTests => "unmatched-tests",
            Self::IdentityMismatch => "identity-mismatch",
        }
    }
}

/// Observed JUnit test identifiers for one `(runner, member)` unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ObservedUnit {
    /// Test IDs that actually executed (`Passed` or `Failed`).
    pub(crate) executed: BTreeSet<String>,
    /// Test IDs collected by the runner and explicitly marked `<skipped/>`.
    pub(crate) skipped: BTreeSet<String>,
}

/// Expected vs observed inventory summary for one `(runner, member)` unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct InventoryEntry {
    pub(crate) runner: &'static str,
    pub(crate) member: String,
    pub(crate) expected: usize,
    pub(crate) observed: usize,
    pub(crate) status: DiscrepancyKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) missing_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unmatched_ids: Vec<String>,
}

/// A planned downstream runner that never started because an earlier runner
/// exited non-zero and aborted a sequential step (for example `nextest`
/// timing out in `quick` before `vitest` could run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SkippedRunner {
    pub(crate) runner: &'static str,
    pub(crate) upstream_runner: String,
    pub(crate) upstream_exit: i32,
}

/// Aggregated active inventory report for a gate step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct InventoryReport {
    pub(crate) step: String,
    pub(crate) units: Vec<InventoryEntry>,
    pub(crate) ok_count: usize,
    pub(crate) zero_tests_count: usize,
    pub(crate) missing_tests_count: usize,
    pub(crate) unmatched_tests_count: usize,
    pub(crate) identity_mismatch_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) skipped_runners: Vec<SkippedRunner>,
}

impl InventoryReport {
    /// Discrepant units only (`status != DiscrepancyKind::Ok`).
    pub(crate) fn discrepancies(&self) -> impl Iterator<Item = &InventoryEntry> {
        self.units
            .iter()
            .filter(|entry| entry.status != DiscrepancyKind::Ok)
    }

    /// Whether any planned unit failed inventory verification.
    pub(crate) fn has_violations(&self) -> bool {
        self.discrepancies().next().is_some()
    }

    /// Formats structured `error[inventory]` and `note[inventory]` diagnostics.
    pub(crate) fn render_diagnostics(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for entry in self.discrepancies() {
            let mut line = format!(
                "error[inventory] step={} runner={} member={} expected={} observed={} status={}",
                self.step,
                entry.runner,
                entry.member,
                entry.expected,
                entry.observed,
                entry.status.label(),
            );
            if !entry.missing_ids.is_empty() {
                let _ = write!(line, " missing=[{}]", format_ids(&entry.missing_ids));
            }
            if !entry.unmatched_ids.is_empty() {
                let _ = write!(line, " unmatched=[{}]", format_ids(&entry.unmatched_ids));
            }
            lines.push(line);
        }
        for skipped in &self.skipped_runners {
            lines.push(format!(
                "note[inventory] step={} runner={} status=skipped-upstream-abort upstream_runner={} upstream_exit={} reason=upstream runner aborted step before downstream runner started",
                self.step, skipped.runner, skipped.upstream_runner, skipped.upstream_exit
            ));
        }
        if !self.units.is_empty() {
            lines.push(format!(
                "note[inventory] step={} summary compared={} ok={} zero_tests={} missing={} unmatched={} identity_mismatch={}",
                self.step,
                self.units.len(),
                self.ok_count,
                self.zero_tests_count,
                self.missing_tests_count,
                self.unmatched_tests_count,
                self.identity_mismatch_count,
            ));
        }
        lines
    }
}

fn format_ids(ids: &[String]) -> String {
    if ids.len() <= MAX_DISPLAYED_IDS {
        return ids.join(", ");
    }
    let shown = ids[..MAX_DISPLAYED_IDS].join(", ");
    format!("{shown}, ... (+{} more)", ids.len() - MAX_DISPLAYED_IDS)
}

/// CLI arguments for `xtask gate inventory`.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// Gate step name being audited (e.g. `t2-suite`, `pre-merge`, `smoke-journeys`).
    #[arg(long)]
    step: String,
    /// Planned members for this step (repeatable or space-separated).
    #[arg(long)]
    members: Vec<String>,
    /// Immutable per-invocation evidence directories containing `manifest.json` (`E1`).
    #[arg(long = "evidence-dir")]
    evidence_dirs: Vec<PathBuf>,
    /// Optional directory containing pre-captured runner listing outputs
    /// (`nextest.json`, `vitest.json`, `playwright.json`, `pytest.txt`).
    #[arg(long)]
    listings_dir: Option<PathBuf>,
    /// Optional explicit saved nextest JSON listing file.
    #[arg(long)]
    nextest_listing: Option<PathBuf>,
    /// Optional explicit saved Vitest JSON listing file.
    #[arg(long)]
    vitest_listing: Option<PathBuf>,
    /// Optional explicit saved Playwright JSON listing file.
    #[arg(long)]
    playwright_listing: Option<PathBuf>,
    /// Optional explicit saved pytest `--collect-only -q` listing file.
    #[arg(long)]
    pytest_listing: Option<PathBuf>,
    /// Optional path to write the structured JSON inventory summary.
    #[arg(long)]
    summary_file: Option<PathBuf>,
}

/// Runs the active fail-closed inventory check: returns `ExitCode::SUCCESS`
/// only when every manifest and required listing is readable and every planned
/// unit matches expected-vs-observed test inventory with zero discrepancies.
pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> ExitCode {
    match run_inner(arguments, environment) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            output::error(&format!(
                "error[inventory] step={} status=error reason={error:#}",
                arguments.step
            ));
            ExitCode::FAILURE
        }
    }
}

type ExpectedMap = BTreeMap<UnitKey, BTreeSet<String>>;
type OwnerMap = BTreeMap<(Runner, String), String>;

fn run_inner(arguments: &Arguments, environment: &Environment) -> Result<bool> {
    let root = environment.root.as_path();
    let workspace_members = WorkspaceMembers::read(&environment.cargo, root).ok();
    let Some(manifests) = load_manifests(&arguments.step, &arguments.evidence_dirs, environment)
    else {
        return Ok(false);
    };
    let raw_members: Vec<String> = arguments
        .members
        .iter()
        .flat_map(|s| s.split_whitespace())
        .filter(|s| !s.is_empty() && *s != "-")
        .map(str::to_owned)
        .collect();
    let selection = read_smoke_selection(&manifests);
    let planned_runners = determine_runners(
        &arguments.step,
        &raw_members,
        workspace_members.as_ref(),
        &manifests,
        &selection,
        has_explicit_listings(arguments),
    );
    let (requested_runners, skipped_runners) =
        partition_upstream_aborted_runners(&arguments.step, &manifests, planned_runners);
    if requested_runners.is_empty() {
        if skipped_runners.is_empty() {
            output::error(&format!(
                "error[inventory] step={} status=zero-runners reason=no test runner evidence recorded for step",
                arguments.step
            ));
            return Ok(false);
        }
        let report = InventoryReport {
            step: arguments.step.clone(),
            units: Vec::new(),
            ok_count: 0,
            zero_tests_count: 0,
            missing_tests_count: 0,
            unmatched_tests_count: 0,
            identity_mismatch_count: 0,
            skipped_runners,
        };
        for line in report.render_diagnostics() {
            output::error(&line);
        }
        write_summary_file(arguments.summary_file.as_deref(), environment, &report)?;
        return Ok(true);
    }
    let (expected, listed_owners, listing_faults) = load_expected_inventory(
        arguments,
        environment,
        &requested_runners,
        workspace_members.as_ref(),
        &selection,
    )?;
    let observed =
        collect_observed_from_manifests(workspace_members.as_ref(), &manifests, &listed_owners)?;
    let planned = (!raw_members.is_empty()).then(|| {
        planned_units_for_members(
            &arguments.step,
            &raw_members,
            workspace_members.as_ref(),
            &requested_runners,
            &manifests,
            &expected,
            &observed,
        )
    });
    let mut report = compare_inventory(&arguments.step, planned.as_ref(), &expected, &observed);
    report.skipped_runners = skipped_runners;
    for line in report.render_diagnostics() {
        output::error(&line);
    }
    write_summary_file(arguments.summary_file.as_deref(), environment, &report)?;
    Ok(!listing_faults && !report.has_violations())
}

fn load_manifests(
    step: &str,
    evidence_dirs: &[PathBuf],
    environment: &Environment,
) -> Option<Vec<(PathBuf, EvidenceManifest)>> {
    if evidence_dirs.is_empty() {
        output::error(&format!(
            "error[inventory] step={step} status=no-evidence reason=no --evidence-dir supplied"
        ));
        return None;
    }
    let mut manifests = Vec::new();
    let mut had_fault = false;
    for dir in evidence_dirs {
        let resolved = environment.path(dir);
        match crate::junit::manifest::read_manifest(&resolved) {
            Ok(manifest) => manifests.push((resolved, manifest)),
            Err(error) => {
                output::error(&format!(
                    "error[inventory] step={step} status=manifest-unreadable dir={} reason={error:#}",
                    resolved.display()
                ));
                had_fault = true;
            }
        }
    }
    (!had_fault).then_some(manifests)
}

fn load_expected_inventory(
    arguments: &Arguments,
    environment: &Environment,
    requested_runners: &BTreeSet<Runner>,
    workspace_members: Option<&WorkspaceMembers>,
    selection: &BTreeMap<Runner, Vec<String>>,
) -> Result<(ExpectedMap, OwnerMap, bool)> {
    let root = environment.root.as_path();
    let quarantined = read_quarantined_ids(root)?;
    let nextest_service_skips = read_nextest_service_skips(root);
    let mut expected: ExpectedMap = BTreeMap::new();
    let mut listed_owners: OwnerMap = BTreeMap::new();
    let mut listing_faults = false;
    let cache = (!has_explicit_listings(arguments))
        .then(|| listing::probe_cache(root))
        .flatten();
    let raw_listings: Vec<(Runner, Result<Option<Vec<u8>>>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = requested_runners
            .iter()
            .copied()
            .map(|runner| {
                let cache = cache.as_ref();
                scope.spawn(move || {
                    (
                        runner,
                        load_listing_bytes(runner, arguments, environment, selection, cache),
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("invariant: listing worker thread panicked"))
            .collect()
    });
    for (runner, loaded) in raw_listings {
        let bytes = match loaded {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                output::error(&format!(
                    "error[inventory] step={} runner={} status=listing-unavailable reason=no listing file found for requested runner",
                    arguments.step,
                    runner.name()
                ));
                listing_faults = true;
                continue;
            }
            Err(error) => {
                output::error(&format!(
                    "error[inventory] step={} runner={} status=listing-unavailable reason={error:#}",
                    arguments.step,
                    runner.name()
                ));
                listing_faults = true;
                continue;
            }
        };
        match parse_expected_listing(runner, root, &bytes) {
            Ok(listed) => accumulate_expected_filtered(
                runner,
                &listed,
                workspace_members,
                &quarantined,
                &nextest_service_skips,
                &mut expected,
                &mut listed_owners,
            ),
            Err(error) => {
                output::error(&format!(
                    "error[inventory] step={} runner={} status=listing-parse-error reason={error:#}",
                    arguments.step,
                    runner.name()
                ));
                listing_faults = true;
            }
        }
    }
    Ok((expected, listed_owners, listing_faults))
}

fn write_summary_file(
    summary_path: Option<&Path>,
    environment: &Environment,
    report: &InventoryReport,
) -> Result<()> {
    let Some(summary_path) = summary_path else {
        return Ok(());
    };
    let resolved = environment.path(summary_path);
    if let Some(parent) = resolved.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(report).context("serializing inventory summary")?;
    std::fs::write(&resolved, format!("{json}\n"))
        .with_context(|| format!("writing {}", resolved.display()))
}

fn has_explicit_listings(arguments: &Arguments) -> bool {
    arguments.listings_dir.is_some()
        || arguments.nextest_listing.is_some()
        || arguments.vitest_listing.is_some()
        || arguments.playwright_listing.is_some()
        || arguments.pytest_listing.is_some()
}

/// Pure inventory comparison per `(runner, member)` unit.
///
/// - When `planned` is `Some`, evaluates every unit in `planned`.
/// - When `planned` is `None`, evaluates the union of keys in `expected` and `observed`.
/// - A unit with `expected == 0` and `observed == 0` is classified [`DiscrepancyKind::Ok`],
///   never a false-positive discrepancy.
/// - Any unexpected zero-test execution, missing listed test ID, or unmatched
///   observed JUnit test ID is classified as a discrepancy naming the exact IDs.
pub(crate) fn compare_inventory(
    step: &str,
    planned: Option<&BTreeSet<UnitKey>>,
    expected: &BTreeMap<UnitKey, BTreeSet<String>>,
    observed: &BTreeMap<UnitKey, ObservedUnit>,
) -> InventoryReport {
    let keys: BTreeSet<UnitKey> = match planned {
        Some(set) => set.clone(),
        None => expected.keys().chain(observed.keys()).cloned().collect(),
    };

    let empty_expected = BTreeSet::new();
    let empty_observed = ObservedUnit::default();
    let mut units = Vec::with_capacity(keys.len());
    let mut ok_count = 0;
    let mut zero_tests_count = 0;
    let mut missing_tests_count = 0;
    let mut unmatched_tests_count = 0;
    let mut identity_mismatch_count = 0;

    for key in keys {
        let exp_set = expected.get(&key).unwrap_or(&empty_expected);
        let obs_unit = observed.get(&key).unwrap_or(&empty_observed);
        let exp_count = exp_set.len();
        let obs_count = obs_unit.executed.len();

        let (status, missing_ids, unmatched_ids) = if exp_count == 0 {
            if obs_count == 0 {
                ok_count += 1;
                (DiscrepancyKind::Ok, Vec::new(), Vec::new())
            } else {
                unmatched_tests_count += 1;
                (
                    DiscrepancyKind::UnmatchedTests,
                    Vec::new(),
                    obs_unit.executed.iter().cloned().collect(),
                )
            }
        } else if obs_count == 0 {
            zero_tests_count += 1;
            (
                DiscrepancyKind::ZeroTestsExecuted,
                exp_set.iter().cloned().collect(),
                Vec::new(),
            )
        } else {
            let missing: Vec<String> = exp_set
                .iter()
                .filter(|id| !obs_unit.executed.contains(*id) && !obs_unit.skipped.contains(*id))
                .cloned()
                .collect();
            let unmatched: Vec<String> = obs_unit
                .executed
                .iter()
                .filter(|id| !exp_set.contains(*id))
                .cloned()
                .collect();
            match (missing.is_empty(), unmatched.is_empty()) {
                (true, true) => {
                    ok_count += 1;
                    (DiscrepancyKind::Ok, Vec::new(), Vec::new())
                }
                (false, true) => {
                    missing_tests_count += 1;
                    (DiscrepancyKind::MissingTests, missing, Vec::new())
                }
                (true, false) => {
                    unmatched_tests_count += 1;
                    (DiscrepancyKind::UnmatchedTests, Vec::new(), unmatched)
                }
                (false, false) => {
                    identity_mismatch_count += 1;
                    (DiscrepancyKind::IdentityMismatch, missing, unmatched)
                }
            }
        };

        units.push(InventoryEntry {
            runner: key.runner,
            member: key.member,
            expected: exp_count,
            observed: obs_count,
            status,
            missing_ids,
            unmatched_ids,
        });
    }

    InventoryReport {
        step: step.to_owned(),
        units,
        ok_count,
        zero_tests_count,
        missing_tests_count,
        unmatched_tests_count,
        identity_mismatch_count,
        skipped_runners: Vec::new(),
    }
}

/// Parses a runner's listing output into expected executable [`Listed`] tests.
///
/// For nextest JSON, respects `ignored` and `filter-match.status == "matches"`
/// when present (so profile default-filters such as `[profile.t2]` or
/// `[profile.quick]` and `#[ignore]` tests are not expected to execute), while
/// accepting minimal fixture JSON without `filter-match`.
pub(crate) fn parse_expected_listing(
    runner: Runner,
    root: &Path,
    bytes: &[u8],
) -> Result<Vec<Listed>> {
    listing::parse_executable(runner, root, bytes)
}

/// Maps parsed runner listings into expected test ID sets per `(runner, member)`
/// and records `(runner, test_id) -> member` for JUnit fallback attribution.
#[cfg(test)]
pub(crate) fn accumulate_expected(
    runner: Runner,
    listed: &[Listed],
    members: Option<&WorkspaceMembers>,
    expected: &mut BTreeMap<UnitKey, BTreeSet<String>>,
    listed_owners: &mut BTreeMap<(Runner, String), String>,
) {
    accumulate_expected_filtered(
        runner,
        listed,
        members,
        &BTreeSet::new(),
        &[],
        expected,
        listed_owners,
    );
}

fn accumulate_expected_filtered(
    runner: Runner,
    listed: &[Listed],
    members: Option<&WorkspaceMembers>,
    quarantined: &BTreeSet<(Runner, String)>,
    nextest_service_skips: &[String],
    expected: &mut BTreeMap<UnitKey, BTreeSet<String>>,
    listed_owners: &mut BTreeMap<(Runner, String), String>,
) {
    for item in listed {
        let id = item.test.as_str();
        if quarantined.contains(&(runner, id.to_owned())) {
            continue;
        }
        if runner == Runner::Nextest && !nextest_service_skips.is_empty() {
            let name = item.test.nextest_name();
            if nextest_service_skips
                .iter()
                .any(|pattern| name.contains(pattern))
            {
                continue;
            }
        }
        let member = member_for_location(runner, &item.location, members);
        let key = UnitKey::new(runner, member.clone());
        expected.entry(key).or_default().insert(id.to_owned());
        listed_owners.insert((runner, id.to_owned()), member);
    }
}

/// Collects observed executed and skipped test IDs across immutable
/// per-invocation evidence manifests per `(runner, member)`.
pub(crate) fn collect_observed_from_manifests(
    members: Option<&WorkspaceMembers>,
    manifests: &[(PathBuf, EvidenceManifest)],
    listed_owners: &BTreeMap<(Runner, String), String>,
) -> Result<BTreeMap<UnitKey, ObservedUnit>> {
    let mut observed: BTreeMap<UnitKey, ObservedUnit> = BTreeMap::new();
    for (dir, manifest) in manifests {
        for runner_ev in &manifest.runners {
            let Some(runner) = Runner::from_name(&runner_ev.runner) else {
                continue;
            };
            for rel_path in &runner_ev.junit_paths {
                let xml_path = dir.join(rel_path);
                let text = std::fs::read_to_string(&xml_path)
                    .with_context(|| format!("reading JUnit {}", xml_path.display()))?;
                let cases = junit::test_cases(runner.name(), &text)
                    .with_context(|| format!("parsing JUnit {}", xml_path.display()))?;
                for case in &cases {
                    let member = member_for_junit_case(runner, case, members, listed_owners);
                    let key = UnitKey::new(runner, member);
                    let unit = observed.entry(key).or_default();
                    match case.ending {
                        Ending::Passed | Ending::Failed => {
                            unit.executed.insert(case.test.clone());
                        }
                        Ending::Skipped => {
                            unit.skipped.insert(case.test.clone());
                        }
                    }
                }
            }
        }
    }
    Ok(observed)
}

fn read_quarantined_ids(root: &Path) -> Result<BTreeSet<(Runner, String)>> {
    let path = root.join(quarantine::LIST);
    if !path.is_file() {
        return Ok(BTreeSet::new());
    }
    let entries = quarantine::read(root)?;
    Ok(entries
        .into_iter()
        .map(|entry| (entry.runner, entry.test.as_str().to_owned()))
        .collect())
}

pub(super) fn read_nextest_service_skips(root: &Path) -> Vec<String> {
    let path = root.join("target/skipped.txt");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_nextest_service_skips(&text)
}

fn parse_nextest_service_skips(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("tests in `")?;
            let (pattern, _) = rest.split_once("` modules: skipped,")?;
            let pattern = pattern.trim();
            (!pattern.is_empty()).then(|| pattern.to_owned())
        })
        .collect()
}

fn read_smoke_selection(
    manifests: &[(PathBuf, EvidenceManifest)],
) -> BTreeMap<Runner, Vec<String>> {
    let mut selection: BTreeMap<Runner, Vec<String>> = BTreeMap::new();
    for (dir, _) in manifests {
        let path = dir.join("selection.tsv");
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let Some((runner_name, arg)) = line.split_once('\t') else {
                continue;
            };
            if let Some(runner) = Runner::from_name(runner_name) {
                selection.entry(runner).or_default().push(arg.to_owned());
            }
        }
    }
    selection
}

fn member_for_location(
    runner: Runner,
    location: &Location,
    members: Option<&WorkspaceMembers>,
) -> String {
    match location {
        Location::Target { package, .. } => package.clone(),
        Location::File {
            path: Some(path), ..
        } => member_for_file(runner, path, members),
        Location::File { path: None, .. } => UNOWNED.to_owned(),
    }
}

fn member_for_file(runner: Runner, raw_path: &str, members: Option<&WorkspaceMembers>) -> String {
    let normalized = raw_path.replace('\\', "/");
    let clean = normalized.trim_start_matches("./");
    if let Some(ws) = members
        && let Some(owner) = ws.owner(clean)
    {
        return strip_runner_prefix(&owner).to_owned();
    }
    infer_member_from_path(runner, clean)
}

fn infer_member_from_path(runner: Runner, path: &str) -> String {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() >= 3 && matches!(segments[0], "sdks" | "adapters" | "integrations") {
        return format!("{}/{}/{}", segments[0], segments[1], segments[2]);
    }
    if segments.len() >= 2 && segments[0] == "test-support" {
        return format!("{}/{}", segments[0], segments[1]);
    }
    if segments.len() >= 2 && matches!(segments[0], "website" | "proving-ground" | "kennel") {
        return segments[0].to_owned();
    }
    if runner == Runner::Playwright && segments.len() >= 2 && segments[0] == "tests" {
        return UNOWNED.to_owned();
    }
    UNOWNED.to_owned()
}

fn member_for_junit_case(
    runner: Runner,
    case: &junit::TestCase,
    members: Option<&WorkspaceMembers>,
    listed_owners: &BTreeMap<(Runner, String), String>,
) -> String {
    if let Some(owner) = listed_owners.get(&(runner, case.test.clone())) {
        return owner.clone();
    }
    match runner {
        Runner::Nextest => {
            let suite = if case.suite.is_empty() {
                case.test
                    .split_once(' ')
                    .map_or(case.test.as_str(), |(s, _)| s)
            } else {
                case.suite.as_str()
            };
            suite.split_once("::").map_or(suite, |(c, _)| c).to_owned()
        }
        Runner::Vitest => {
            let file = if case.classname.is_empty() {
                case.suite.as_str()
            } else {
                case.classname.as_str()
            };
            member_for_file(runner, file, members)
        }
        Runner::Playwright => {
            let file = if case.classname.is_empty() {
                case.test
                    .split_once(" › ")
                    .map_or(case.suite.as_str(), |(f, _)| f)
            } else {
                case.classname.as_str()
            };
            member_for_file(runner, file, members)
        }
        Runner::Pytest => {
            let file = case
                .test
                .split_once("::")
                .map_or(case.classname.as_str(), |(f, _)| f);
            member_for_file(runner, file, members)
        }
    }
}

fn t2_skips_playwright(step: &str) -> bool {
    step == "t2-suite"
        && std::env::var("GOODFETCH_T2_SKIP_PLAYWRIGHT")
            .ok()
            .as_deref()
            == Some("1")
}

fn planned_units_for_members(
    step: &str,
    raw_members: &[String],
    members: Option<&WorkspaceMembers>,
    active_runners: &BTreeSet<Runner>,
    manifests: &[(PathBuf, EvidenceManifest)],
    expected: &ExpectedMap,
    observed: &BTreeMap<UnitKey, ObservedUnit>,
) -> BTreeSet<UnitKey> {
    let allow_playwright = step != "quick"
        && !t2_skips_playwright(step)
        && active_runners.contains(&Runner::Playwright);
    let kinds: BTreeMap<String, Kind> = members.map(|ws| ws.all().collect()).unwrap_or_default();
    let mut units = BTreeSet::new();
    for raw in raw_members {
        add_planned_member(
            raw,
            &kinds,
            active_runners,
            allow_playwright,
            expected,
            &mut units,
        );
    }
    if matches!(step, "quick" | "pre-merge") {
        let non_rust: BTreeSet<&'static str> = manifests
            .iter()
            .flat_map(|(_, m)| &m.runners)
            .filter_map(|r| Runner::from_name(&r.runner))
            .filter(|r| *r != Runner::Nextest)
            .map(Runner::name)
            .collect();
        for key in expected.keys().chain(observed.keys()) {
            if non_rust.contains(key.runner) {
                units.insert(key.clone());
            }
        }
    }
    units
}

fn add_planned_member(
    raw: &str,
    kinds: &BTreeMap<String, Kind>,
    active_runners: &BTreeSet<Runner>,
    allow_playwright: bool,
    expected: &ExpectedMap,
    units: &mut BTreeSet<UnitKey>,
) {
    let mut insert_if_active = |runner: Runner, member: &str| {
        if active_runners.contains(&runner) && (runner != Runner::Playwright || allow_playwright) {
            units.insert(UnitKey::new(runner, member));
        }
    };
    if raw == UNOWNED {
        for runner in [Runner::Vitest, Runner::Playwright, Runner::Pytest] {
            let key = UnitKey::new(runner, UNOWNED);
            if active_runners.contains(&runner) && expected.contains_key(&key) {
                units.insert(key);
            }
        }
        return;
    }
    if let Some(krate) = raw.strip_prefix("nextest:") {
        insert_if_active(Runner::Nextest, krate);
    } else if let Some(folder) = raw.strip_prefix("ts:") {
        insert_if_active(Runner::Vitest, folder);
        let pw = UnitKey::new(Runner::Playwright, folder);
        if allow_playwright && expected.contains_key(&pw) {
            units.insert(pw);
        }
    } else if let Some(folder) = raw.strip_prefix("vitest:") {
        insert_if_active(Runner::Vitest, folder);
    } else if let Some(folder) = raw.strip_prefix("playwright:") {
        insert_if_active(Runner::Playwright, folder);
    } else if let Some(folder) = raw.strip_prefix("pytest:") {
        insert_if_active(Runner::Pytest, folder);
    } else {
        match kinds.get(raw) {
            Some(Kind::Crate) => insert_if_active(Runner::Nextest, raw),
            Some(Kind::TypeScript) => {
                insert_if_active(Runner::Vitest, raw);
                let pw = UnitKey::new(Runner::Playwright, raw);
                if allow_playwright && expected.contains_key(&pw) {
                    units.insert(pw);
                }
            }
            Some(Kind::Python) => insert_if_active(Runner::Pytest, raw),
            None => {
                let mut matched = false;
                for runner in Runner::ALL {
                    let key = UnitKey::new(runner, raw);
                    if active_runners.contains(&runner) && expected.contains_key(&key) {
                        insert_if_active(runner, raw);
                        matched = true;
                    }
                }
                if !matched {
                    insert_if_active(infer_fallback_runner(raw), raw);
                }
            }
        }
    }
}

fn infer_fallback_runner(raw: &str) -> Runner {
    if raw.ends_with(".spec.ts") {
        Runner::Playwright
    } else if raw.contains('/') {
        let is_py = Path::new(raw)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"));
        if raw.contains("python") || is_py {
            Runner::Pytest
        } else {
            Runner::Vitest
        }
    } else {
        Runner::Nextest
    }
}

fn determine_runners(
    step: &str,
    raw_members: &[String],
    members: Option<&WorkspaceMembers>,
    manifests: &[(PathBuf, EvidenceManifest)],
    selection: &BTreeMap<Runner, Vec<String>>,
    explicit_listings: bool,
) -> BTreeSet<Runner> {
    let mut runners = BTreeSet::new();
    for (_, manifest) in manifests {
        for r in &manifest.runners {
            if let Some(runner) = Runner::from_name(&r.runner) {
                runners.insert(runner);
            }
        }
    }
    // `smoke-journeys` runs only selected smoke runners (and may skip Vitest
    // or pytest when `t2-suite` already proved them under `N2`), so scope to
    // the union of runners recorded in its evidence manifests and those
    // scheduled in `selection.tsv` unless explicit fixture listings were
    // provided.
    if step == "smoke-journeys" && !explicit_listings {
        runners.extend(selection.keys().copied());
        return runners;
    }
    let kinds: BTreeMap<String, Kind> = members.map(|ws| ws.all().collect()).unwrap_or_default();
    for raw in raw_members {
        if raw.starts_with("nextest:") {
            runners.insert(Runner::Nextest);
        } else if raw.starts_with("ts:") {
            runners.insert(Runner::Vitest);
            if step != "quick" {
                runners.insert(Runner::Playwright);
            }
        } else if raw.starts_with("vitest:") {
            runners.insert(Runner::Vitest);
        } else if raw.starts_with("playwright:") {
            if step != "quick" {
                runners.insert(Runner::Playwright);
            }
        } else if raw.starts_with("pytest:") {
            runners.insert(Runner::Pytest);
        } else if raw == UNOWNED {
            runners.insert(Runner::Vitest);
            if step != "quick" {
                runners.insert(Runner::Playwright);
            }
            runners.insert(Runner::Pytest);
        } else {
            match kinds.get(raw) {
                Some(Kind::Crate) => {
                    runners.insert(Runner::Nextest);
                }
                Some(Kind::TypeScript) => {
                    runners.insert(Runner::Vitest);
                    if step != "quick" {
                        runners.insert(Runner::Playwright);
                    }
                }
                Some(Kind::Python) => {
                    runners.insert(Runner::Pytest);
                }
                None => {
                    let inferred = infer_fallback_runner(raw);
                    if inferred != Runner::Playwright || step != "quick" {
                        runners.insert(inferred);
                    }
                }
            }
        }
    }
    if runners.is_empty() && !explicit_listings {
        for runner in Runner::ALL {
            if runner != Runner::Playwright || step != "quick" {
                runners.insert(runner);
            }
        }
    }
    if step == "quick" || t2_skips_playwright(step) {
        runners.remove(&Runner::Playwright);
    }
    runners
}

fn sequential_runner_order(runner_name: &str) -> Option<u8> {
    match runner_name {
        "nextest" | "doctests" | "insta" => Some(0),
        "vitest" => Some(1),
        "playwright" => Some(2),
        "pytest" => Some(3),
        _ => None,
    }
}

/// Returns `(failed_order, upstream_runner, upstream_exit)` only when a
/// non-chunked failing manifest actually aborted sequentially at `failed_order`
/// (i.e. no runner with `order > failed_order`, and no unknown runner, ran in
/// that manifest). Keep-going and parallel manifests execute higher-order
/// runners after an upstream failure and must never authorize skipping any
/// dropped runner.
fn sequential_manifest_abort(manifest: &EvidenceManifest) -> Option<(u8, &str, i32)> {
    if manifest.chunk.is_some() || manifest.exit_status == 0 {
        return None;
    }
    let min_failed = manifest
        .runners
        .iter()
        .filter(|entry| entry.exit_status != 0)
        .filter_map(|entry| {
            sequential_runner_order(&entry.runner)
                .map(|order| (order, entry.runner.as_str(), entry.exit_status))
        })
        .min_by_key(|&(order, _, _)| order)?;
    let max_executed_order = manifest
        .runners
        .iter()
        .try_fold(None, |max_order: Option<u8>, entry| {
            let order = sequential_runner_order(&entry.runner)?;
            Some(Some(max_order.map_or(order, |cur| cur.max(order))))
        })
        .flatten();
    (max_executed_order == Some(min_failed.0)).then_some(min_failed)
}

/// Separates planned runners that never started because an earlier runner
/// exited non-zero and aborted a sequential fail-fast step (`quick` or
/// `pre-merge`) from runners that must still be inventory-verified.
///
/// Never skips runners on green steps, on `t2-suite` / `smoke-journeys`
/// (which run with keep-going / parallel runners and ratchet evaluation),
/// on keep-going or parallel non-chunked manifests where a runner with
/// `order > min_failed.order` executed anyway, when the runner actually
/// executed (even with exit non-zero), or when only a downstream runner failed.
fn partition_upstream_aborted_runners(
    step: &str,
    manifests: &[(PathBuf, EvidenceManifest)],
    requested_runners: BTreeSet<Runner>,
) -> (BTreeSet<Runner>, Vec<SkippedRunner>) {
    if !matches!(step, "quick" | "pre-merge") {
        return (requested_runners, Vec::new());
    }
    let executed_runners: BTreeSet<Runner> = manifests
        .iter()
        .flat_map(|(_, manifest)| &manifest.runners)
        .filter_map(|entry| Runner::from_name(&entry.runner))
        .collect();
    let earliest_abort = manifests
        .iter()
        .filter_map(|(_, manifest)| sequential_manifest_abort(manifest))
        .min_by_key(|&(order, _, _)| order);
    let Some((failed_order, upstream_runner, upstream_exit)) = earliest_abort else {
        return (requested_runners, Vec::new());
    };
    let mut active = BTreeSet::new();
    let mut skipped = Vec::new();
    for runner in requested_runners {
        let is_unstarted_downstream = !executed_runners.contains(&runner)
            && sequential_runner_order(runner.name()).is_some_and(|order| order > failed_order);
        if is_unstarted_downstream {
            skipped.push(SkippedRunner {
                runner: runner.name(),
                upstream_runner: upstream_runner.to_owned(),
                upstream_exit,
            });
        } else {
            active.insert(runner);
        }
    }
    (active, skipped)
}

fn load_listing_bytes(
    runner: Runner,
    arguments: &Arguments,
    environment: &Environment,
    selection: &BTreeMap<Runner, Vec<String>>,
    cache: Option<&listing::ListingCache>,
) -> Result<Option<Vec<u8>>> {
    let explicit = match runner {
        Runner::Nextest => arguments.nextest_listing.as_ref(),
        Runner::Vitest => arguments.vitest_listing.as_ref(),
        Runner::Playwright => arguments.playwright_listing.as_ref(),
        Runner::Pytest => arguments.pytest_listing.as_ref(),
    };
    if let Some(path) = explicit {
        let resolved = environment.path(path);
        let bytes = std::fs::read(&resolved)
            .with_context(|| format!("reading explicit listing {}", resolved.display()))?;
        return Ok(Some(bytes));
    }
    if let Some(dir) = &arguments.listings_dir {
        let file_name = match runner {
            Runner::Nextest => "nextest.json",
            Runner::Vitest => "vitest.json",
            Runner::Playwright => "playwright.json",
            Runner::Pytest => "pytest.txt",
        };
        let path = environment.path(dir).join(file_name);
        if path.is_file() {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("reading listing {}", path.display()))?;
            return Ok(Some(bytes));
        }
        return Ok(None);
    }
    live_listing_bytes(runner, &arguments.step, environment, selection, cache).map(Some)
}

fn test_suite_for_step(step: &str) -> &'static str {
    match step {
        "release" => "release",
        "quick" => "quick",
        _ => "pre-merge",
    }
}

/// Returns extra runner CLI args and environment variables for `t2-suite`
/// executable test listing so `inventory` and `subblock_exec` (L2 resume) stay
/// in lockstep with `ci/just/test.just`.
pub(super) fn t2_listing_exclusions(
    runner: Runner,
    vitest_t2_tags_filter: Option<&str>,
    skip_pytest_attached: bool,
    skip_mcp: bool,
) -> (Vec<String>, Vec<(&'static str, &'static str)>) {
    let mut extra_args = Vec::new();
    let mut extra_env = Vec::new();
    match runner {
        Runner::Vitest => {
            extra_env.push(("GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS", "1"));
            if skip_mcp {
                extra_env.push(("GOODFETCH_T2_SKIP_MCP_CONFORMANCE", "1"));
            }
            if let Some(filter) = vitest_t2_tags_filter
                && !filter.trim().is_empty()
            {
                extra_args.push(format!("--tags-filter={}", filter.trim()));
            }
        }
        Runner::Pytest => {
            extra_args.push("--ignore-glob=*/tests/journeys/*".to_owned());
            extra_args.push("--ignore-glob=**/test_*_docs_samples.py".to_owned());
            if skip_pytest_attached {
                extra_args.push("--ignore-glob=**/test_*_attached.py".to_owned());
            }
            if skip_mcp {
                extra_args.push("--ignore-glob=conformance/mcp/*".to_owned());
            }
        }
        Runner::Nextest | Runner::Playwright => {}
    }
    (extra_args, extra_env)
}

fn live_listing_bytes(
    runner: Runner,
    step: &str,
    environment: &Environment,
    selection: &BTreeMap<Runner, Vec<String>>,
    cache: Option<&listing::ListingCache>,
) -> Result<Vec<u8>> {
    let ci = std::env::var_os("CI").is_some_and(|v| !v.is_empty());
    let (cargo_profile, nextest_profile) = nextest_profiles_for_step(step, ci);
    let mut extra_args: Vec<String> = selection.get(&runner).cloned().unwrap_or_default();
    let mut extra_env: Vec<(&'static str, &'static str)> = Vec::new();
    if step == "t2-suite" && extra_args.is_empty() {
        let skip_mcp = std::env::var("GOODFETCH_T2_SKIP_MCP_CONFORMANCE")
            .ok()
            .as_deref()
            == Some("1");
        let skip_pytest_attached = std::env::var("GOODFETCH_T2_SKIP_PYTEST_ATTACHED")
            .ok()
            .as_deref()
            == Some("1");
        let tags_filter = std::env::var("GOODFETCH_VITEST_T2_TAGS_FILTER").ok();
        let (t2_args, t2_env) = t2_listing_exclusions(
            runner,
            tags_filter.as_deref(),
            skip_pytest_attached,
            skip_mcp,
        );
        extra_args.extend(t2_args);
        extra_env.extend(t2_env);
    }
    let prebuilt_override = std::env::var("GOODFETCH_DOCS_SITE_PREBUILT").ok();
    if runner == Runner::Playwright {
        extra_env.extend(playwright_listing_extra_env(
            environment.root.as_path(),
            step,
            prebuilt_override.as_deref(),
        ));
    }
    listing::output_with_cache(
        cache,
        runner,
        environment.root.as_path(),
        &environment.cargo,
        &listing::ListingOptions {
            cargo_profile,
            nextest_profile,
            target_directory: None,
            changed_since: None,
            test_suite: Some(test_suite_for_step(step)),
            quick: step == "quick",
            extra_args: &extra_args,
            extra_env: &extra_env,
        },
    )
}

fn playwright_listing_extra_env(
    root: &Path,
    step: &str,
    prebuilt_override: Option<&str>,
) -> Vec<(&'static str, &'static str)> {
    if !matches!(step, "t2-suite" | "pre-merge") {
        return Vec::new();
    }
    let mut extra_env = vec![
        ("GOODFETCH_DOCS_AXE_SEPARATE", "1"),
        ("GOODFETCH_DOCS_LINKS_SEPARATE", "1"),
    ];
    let prebuilt = match prebuilt_override.map(str::trim).filter(|v| !v.is_empty()) {
        Some("1") => true,
        Some(_) => false,
        None => root.join("target/docs-site/build/sitemap.xml").is_file(),
    };
    if prebuilt {
        extra_env.push(("GOODFETCH_DOCS_SITE_PREBUILT", "1"));
    }
    extra_env
}

/// Maps a gate step name and CI flag to `(cargo_profile, nextest_profile)`,
/// matching `justfile`'s `test_profile` (`ci-test` in CI, `test` locally) and
/// `.config/nextest.toml`'s suite profiles.
fn nextest_profiles_for_step(step: &str, ci: bool) -> (Option<&'static str>, Option<&'static str>) {
    let cargo_profile = if ci { Some("ci-test") } else { Some("test") };
    let nextest_profile = match step {
        "t2-suite" => Some("t2"),
        "pre-merge" | "smoke-journeys" => Some("ci"),
        "quick" => Some("quick"),
        _ => None,
    };
    (cargo_profile, nextest_profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_expected_four_runners(root: &Path) -> (ExpectedMap, OwnerMap) {
        let ts_file = root.join("sdks/typescript/foxhound/tests/crawl.test.ts");
        let pw_file = root.join("website/tests/docs.spec.ts");
        std::fs::create_dir_all(ts_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pw_file.parent().unwrap()).unwrap();
        std::fs::write(&ts_file, "// test").unwrap();
        std::fs::write(&pw_file, "// spec").unwrap();

        let nextest_json = br#"{
          "rust-suites": {
            "goodfetch-engine::it": {
              "package-name": "goodfetch-engine",
              "kind": "test",
              "binary-name": "it",
              "testcases": { "a": {}, "b": {} }
            },
            "goodfetch-frontier::it": {
              "package-name": "goodfetch-frontier",
              "kind": "test",
              "binary-name": "it",
              "testcases": { "c": {} }
            }
          }
        }"#;
        let vitest_json = format!(
            r#"[{{"name":"crawl > works","file":"{}"}},{{"name":"crawl > retries","file":"{}"}}]"#,
            ts_file.display(),
            ts_file.display()
        );
        let playwright_json = format!(
            r#"{{"config":{{"rootDir":"{}"}},"suites":[{{"title":"website/tests/docs.spec.ts","file":"website/tests/docs.spec.ts","specs":[{{"title":"loads home"}}],"suites":[]}}]}}"#,
            root.display()
        );
        let pytest_txt = b"sdks/python/foxhound/tests/test_crawl.py::test_ok\n";

        let mut expected = BTreeMap::new();
        let mut owners = BTreeMap::new();
        for (runner, bytes) in [
            (Runner::Nextest, nextest_json.as_slice()),
            (Runner::Vitest, vitest_json.as_bytes()),
            (Runner::Playwright, playwright_json.as_bytes()),
            (Runner::Pytest, pytest_txt.as_slice()),
        ] {
            let listed = parse_expected_listing(runner, root, bytes).unwrap();
            accumulate_expected(runner, &listed, None, &mut expected, &mut owners);
        }
        (expected, owners)
    }

    #[test]
    fn compares_expected_vs_observed_across_all_four_runners() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (expected, owners) = fixture_expected_four_runners(root);

        let ev = root.join("ev-001");
        std::fs::create_dir_all(&ev).unwrap();
        std::fs::write(
            ev.join("nextest.xml"),
            r#"<testsuites tests="2"><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="a"/><testcase classname="goodfetch-engine::it" name="b"/></testsuite></testsuites>"#,
        )
        .unwrap();
        std::fs::write(
            ev.join("vitest.xml"),
            r#"<testsuites><testsuite name="sdks/typescript/foxhound/tests/crawl.test.ts"><testcase classname="sdks/typescript/foxhound/tests/crawl.test.ts" name="crawl &gt; works"/></testsuite></testsuites>"#,
        )
        .unwrap();
        std::fs::write(
            ev.join("playwright.xml"),
            r#"<testsuites><testsuite name="website/tests/docs.spec.ts"><testcase classname="website/tests/docs.spec.ts" name="loads home"/></testsuite></testsuites>"#,
        )
        .unwrap();
        std::fs::write(
            ev.join("pytest.xml"),
            r#"<testsuites><testsuite name="pytest" tests="0"/></testsuites>"#,
        )
        .unwrap();
        std::fs::write(
            ev.join("manifest.json"),
            r#"{"schema_version":1,"invocation_id":"001","step":"t2-suite","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]},{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]},{"runner":"playwright","exit_status":0,"junit_paths":["playwright.xml"]},{"runner":"pytest","exit_status":0,"junit_paths":["pytest.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();
        let manifest = crate::junit::manifest::read_manifest(&ev).unwrap();
        let observed = collect_observed_from_manifests(None, &[(ev, manifest)], &owners).unwrap();

        let mut planned: BTreeSet<UnitKey> = expected.keys().cloned().collect();
        planned.insert(UnitKey::new(Runner::Nextest, "goodfetch-types-empty"));

        let report = compare_inventory("t2-suite", Some(&planned), &expected, &observed);
        assert!(report.has_violations());
        assert_eq!(report.ok_count, 3, "{report:?}");
        assert_eq!(report.zero_tests_count, 2, "{report:?}");
        assert_eq!(report.missing_tests_count, 1, "{report:?}");
        assert_eq!(report.unmatched_tests_count, 0, "{report:?}");
        assert_eq!(report.identity_mismatch_count, 0, "{report:?}");

        let by_key: BTreeMap<(&str, &str), &InventoryEntry> = report
            .units
            .iter()
            .map(|e| ((e.runner, e.member.as_str()), e))
            .collect();
        assert_eq!(
            by_key[&("nextest", "goodfetch-engine")].status,
            DiscrepancyKind::Ok
        );
        assert_eq!(
            by_key[&("nextest", "goodfetch-types-empty")].status,
            DiscrepancyKind::Ok
        );
        assert_eq!(
            by_key[&("nextest", "goodfetch-frontier")].status,
            DiscrepancyKind::ZeroTestsExecuted
        );
        assert_eq!(
            by_key[&("nextest", "goodfetch-frontier")].missing_ids,
            vec!["goodfetch-frontier::it c".to_owned()]
        );
        assert_eq!(
            by_key[&("vitest", "sdks/typescript/foxhound")].status,
            DiscrepancyKind::MissingTests
        );
        assert_eq!(
            by_key[&("vitest", "sdks/typescript/foxhound")].missing_ids,
            vec!["crawl > retries".to_owned()]
        );
        assert_eq!(
            by_key[&("playwright", "website")].status,
            DiscrepancyKind::Ok
        );
        assert_eq!(
            by_key[&("pytest", "sdks/python/foxhound")].status,
            DiscrepancyKind::ZeroTestsExecuted
        );
        assert_eq!(
            by_key[&("pytest", "sdks/python/foxhound")].missing_ids,
            vec!["sdks/python/foxhound/tests/test_crawl.py::test_ok".to_owned()]
        );

        let diagnostics = report.render_diagnostics().join("\n");
        assert!(
            diagnostics.contains(
                "error[inventory] step=t2-suite runner=vitest member=sdks/typescript/foxhound expected=2 observed=1 status=missing-tests missing=[crawl > retries]"
            ),
            "{diagnostics}"
        );
    }

    #[test]
    fn swapped_test_identity_with_same_count_fails_as_identity_mismatch() {
        let key = UnitKey::new(Runner::Nextest, "goodfetch-engine");
        let expected = BTreeMap::from([(
            key.clone(),
            BTreeSet::from([
                "goodfetch-engine::it alpha".to_owned(),
                "goodfetch-engine::it beta".to_owned(),
            ]),
        )]);
        let observed = BTreeMap::from([(
            key.clone(),
            ObservedUnit {
                executed: BTreeSet::from([
                    "goodfetch-engine::it alpha".to_owned(),
                    "goodfetch-engine::it unexpected_gamma".to_owned(),
                ]),
                skipped: BTreeSet::new(),
            },
        )]);
        let planned = BTreeSet::from([key]);

        let report = compare_inventory("t2-suite", Some(&planned), &expected, &observed);
        assert!(report.has_violations());
        assert_eq!(report.identity_mismatch_count, 1, "{report:?}");
        assert_eq!(report.units[0].status, DiscrepancyKind::IdentityMismatch);
        assert_eq!(
            report.units[0].missing_ids,
            vec!["goodfetch-engine::it beta".to_owned()]
        );
        assert_eq!(
            report.units[0].unmatched_ids,
            vec!["goodfetch-engine::it unexpected_gamma".to_owned()]
        );
        let diag = report.render_diagnostics().join("\n");
        assert!(
            diag.contains(
                "error[inventory] step=t2-suite runner=nextest member=goodfetch-engine expected=2 observed=2 status=identity-mismatch missing=[goodfetch-engine::it beta] unmatched=[goodfetch-engine::it unexpected_gamma]"
            ),
            "{diag}"
        );
    }

    #[test]
    fn unexpected_observed_test_on_zero_expected_unit_fails_as_unmatched() {
        let key = UnitKey::new(Runner::Pytest, "sdks/python/foxhound");
        let expected = BTreeMap::new();
        let observed = BTreeMap::from([(
            key.clone(),
            ObservedUnit {
                executed: BTreeSet::from([
                    "sdks/python/foxhound/tests/test_extra.py::test_ghost".to_owned()
                ]),
                skipped: BTreeSet::new(),
            },
        )]);
        let planned = BTreeSet::from([key]);

        let report = compare_inventory("t2-suite", Some(&planned), &expected, &observed);
        assert!(report.has_violations());
        assert_eq!(report.unmatched_tests_count, 1, "{report:?}");
        assert_eq!(report.units[0].status, DiscrepancyKind::UnmatchedTests);
        assert_eq!(
            report.units[0].unmatched_ids,
            vec!["sdks/python/foxhound/tests/test_extra.py::test_ghost".to_owned()]
        );
    }

    #[test]
    fn nextest_expected_parser_excludes_default_filtered_and_ignored_tests() {
        let json = br#"{
          "rust-suites": {
            "goodfetch-test-support::it": {
              "package-name": "goodfetch-test-support",
              "kind": "test",
              "binary-name": "it",
              "testcases": {
                "cli::runs": { "ignored": false, "filter-match": { "status": "matches" } },
                "toxiproxy::cut": { "ignored": false, "filter-match": { "status": "mismatch", "reason": "default-filter" } },
                "child::helper": { "ignored": true, "filter-match": { "status": "matches" } }
              }
            }
          }
        }"#;
        let listed = parse_expected_listing(Runner::Nextest, Path::new("."), json).unwrap();
        let ids: Vec<&str> = listed.iter().map(|l| l.test.as_str()).collect();
        assert_eq!(ids, vec!["goodfetch-test-support::it cli::runs"]);
    }

    #[test]
    fn legitimate_zero_test_unit_is_never_flagged_as_discrepancy() {
        let planned = BTreeSet::from([UnitKey::new(Runner::Nextest, "goodfetch-schema-only")]);
        let report = compare_inventory(
            "t2-suite",
            Some(&planned),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert!(!report.has_violations());
        assert_eq!(report.ok_count, 1);
        assert_eq!(report.zero_tests_count, 0);
        assert_eq!(report.missing_tests_count, 0);
        assert_eq!(report.discrepancies().count(), 0);
    }

    #[test]
    fn nextest_profiles_separate_cargo_profile_from_nextest_profile() {
        for (step, expected_nextest) in [
            ("t2-suite", Some("t2")),
            ("pre-merge", Some("ci")),
            ("quick", Some("quick")),
            ("smoke-journeys", Some("ci")),
            ("other-step", None),
        ] {
            assert_eq!(
                nextest_profiles_for_step(step, false),
                (Some("test"), expected_nextest),
                "local profile mapping for {step}"
            );
            assert_eq!(
                nextest_profiles_for_step(step, true),
                (Some("ci-test"), expected_nextest),
                "CI profile mapping for {step}"
            );
        }
    }

    #[test]
    fn runner_prefixes_route_all_five_explicit_tokens_cleanly() {
        let raw = vec![
            "nextest:goodfetch-engine".to_owned(),
            "ts:adapters/collie/langchain".to_owned(),
            "vitest:sdks/typescript/foxhound".to_owned(),
            "playwright:website".to_owned(),
            "pytest:adapters/collie/langchain".to_owned(),
        ];
        let runners = determine_runners("t2-suite", &raw, None, &[], &BTreeMap::new(), false);
        assert_eq!(
            runners,
            BTreeSet::from([
                Runner::Nextest,
                Runner::Vitest,
                Runner::Playwright,
                Runner::Pytest,
            ])
        );

        let expected = BTreeMap::from([(
            UnitKey::new(Runner::Playwright, "adapters/collie/langchain"),
            BTreeSet::from(["adapters/collie/langchain/tests/a.spec.ts › ok".to_owned()]),
        )]);
        let units = planned_units_for_members(
            "t2-suite",
            &raw,
            None,
            &runners,
            &[],
            &expected,
            &BTreeMap::new(),
        );
        assert_eq!(
            units,
            BTreeSet::from([
                UnitKey::new(Runner::Nextest, "goodfetch-engine"),
                UnitKey::new(Runner::Vitest, "adapters/collie/langchain"),
                UnitKey::new(Runner::Playwright, "adapters/collie/langchain"),
                UnitKey::new(Runner::Vitest, "sdks/typescript/foxhound"),
                UnitKey::new(Runner::Playwright, "website"),
                UnitKey::new(Runner::Pytest, "adapters/collie/langchain"),
            ])
        );
    }

    #[test]
    fn quick_step_never_expects_playwright_tests() {
        let raw = vec![
            "ts:sdks/typescript/collie".to_owned(),
            "playwright:website".to_owned(),
        ];
        let runners = determine_runners("quick", &raw, None, &[], &BTreeMap::new(), false);
        assert!(!runners.contains(&Runner::Playwright), "{runners:?}");
        assert!(runners.contains(&Runner::Vitest), "{runners:?}");
    }

    #[test]
    fn t2_suite_part_scopes_inventory_to_planned_non_rust_members_only() {
        let raw = vec!["ts:website".to_owned()];
        let runners = BTreeSet::from([Runner::Vitest, Runner::Playwright]);
        let manifest = EvidenceManifest {
            schema_version: 1,
            invocation_id: "001".to_owned(),
            step: "t2-suite".to_owned(),
            chunk: None,
            exit_status: 0,
            runners: vec![crate::junit::manifest::RunnerEvidence {
                runner: "vitest".to_owned(),
                exit_status: 0,
                junit_paths: vec!["vitest.xml".to_owned()],
            }],
            phases: Vec::new(),
            non_test_failures: Vec::new(),
        };
        let expected = BTreeMap::from([
            (
                UnitKey::new(Runner::Vitest, "website"),
                BTreeSet::from(["website/tests/a.test.ts > ok".to_owned()]),
            ),
            (
                UnitKey::new(Runner::Vitest, "sdks/typescript/collie"),
                BTreeSet::from(["sdks/typescript/collie/tests/b.test.ts > untouched".to_owned()]),
            ),
            (
                UnitKey::new(Runner::Playwright, "website"),
                BTreeSet::from(["website/tests/p.spec.ts › ok".to_owned()]),
            ),
        ]);
        let units = planned_units_for_members(
            "t2-suite",
            &raw,
            None,
            &runners,
            &[(PathBuf::from("ev"), manifest)],
            &expected,
            &BTreeMap::new(),
        );
        assert_eq!(
            units,
            BTreeSet::from([
                UnitKey::new(Runner::Vitest, "website"),
                UnitKey::new(Runner::Playwright, "website"),
            ]),
            "member-scoped t2-suite inventory must not pull in untouched non-Rust packages"
        );
    }

    #[test]
    fn service_skips_extract_backtick_module_patterns_from_skipped_txt_prose() {
        let skipped_txt = "\
tests in `extra_loopback::` modules: skipped, this host lacks a second loopback address\n\
visual projects: skipped, no display server\n\
tests in `` modules: skipped, empty pattern ignored\n";
        let patterns = parse_nextest_service_skips(skipped_txt);
        assert_eq!(patterns, vec!["extra_loopback::".to_owned()]);

        let nextest_json = br#"{
          "rust-suites": {
            "goodfetch-engine::it": {
              "package-name": "goodfetch-engine",
              "kind": "test",
              "binary-name": "it",
              "testcases": {
                "extra_loopback::binds_second_ip": {},
                "lease::acquires_lock": {}
              }
            }
          }
        }"#;
        let listed = parse_expected_listing(Runner::Nextest, Path::new("/ws"), nextest_json)
            .expect("parse nextest");
        let mut expected = BTreeMap::new();
        let mut owners = BTreeMap::new();
        accumulate_expected_filtered(
            Runner::Nextest,
            &listed,
            None,
            &BTreeSet::new(),
            &patterns,
            &mut expected,
            &mut owners,
        );
        let unit = expected
            .get(&UnitKey::new(Runner::Nextest, "goodfetch-engine"))
            .expect("goodfetch-engine expected unit");
        assert!(
            !unit.contains("goodfetch-engine::it extra_loopback::binds_second_ip"),
            "service-skipped test must be excluded: {unit:?}"
        );
        assert!(
            unit.contains("goodfetch-engine::it lease::acquires_lock"),
            "non-skipped test must remain expected: {unit:?}"
        );
    }

    #[test]
    fn smoke_journeys_determine_runners_includes_scheduled_selection_tsv_runners() {
        use crate::junit::manifest::RunnerEvidence;
        let manifest = EvidenceManifest {
            schema_version: 1,
            invocation_id: "001-smoke-journeys".to_owned(),
            step: "smoke-journeys".to_owned(),
            chunk: None,
            exit_status: 0,
            runners: vec![RunnerEvidence {
                runner: "nextest".to_owned(),
                exit_status: 0,
                junit_paths: vec!["nextest.xml".to_owned()],
            }],
            phases: Vec::new(),
            non_test_failures: Vec::new(),
        };
        let manifests = vec![(PathBuf::from("/ev"), manifest)];
        let selection = BTreeMap::from([
            (
                Runner::Nextest,
                vec!["-E".to_owned(), "test(j001)".to_owned()],
            ),
            (
                Runner::Vitest,
                vec!["sdks/typescript/collie/tests/journeys/J-001.test.ts".to_owned()],
            ),
        ]);
        let runners = determine_runners("smoke-journeys", &[], None, &manifests, &selection, false);
        assert_eq!(
            runners,
            BTreeSet::from([Runner::Nextest, Runner::Vitest]),
            "scheduled selection.tsv runners must be unioned without adding omitted pytest"
        );
    }

    #[test]
    fn test_suite_for_step_maps_gate_steps() {
        assert_eq!(test_suite_for_step("quick"), "quick");
        assert_eq!(test_suite_for_step("t2-suite"), "pre-merge");
        assert_eq!(test_suite_for_step("pre-merge"), "pre-merge");
        assert_eq!(test_suite_for_step("smoke-journeys"), "pre-merge");
        assert_eq!(test_suite_for_step("release"), "release");
    }

    #[test]
    fn quick_part_with_rust_only_members_plans_manifest_vitest_and_pytest_units() {
        use crate::junit::manifest::RunnerEvidence;
        let manifest = EvidenceManifest {
            schema_version: 1,
            invocation_id: "001-quick".to_owned(),
            step: "quick".to_owned(),
            chunk: None,
            exit_status: 0,
            runners: vec![
                RunnerEvidence {
                    runner: "nextest".to_owned(),
                    exit_status: 0,
                    junit_paths: vec!["nextest.xml".to_owned()],
                },
                RunnerEvidence {
                    runner: "vitest".to_owned(),
                    exit_status: 0,
                    junit_paths: vec!["vitest.xml".to_owned()],
                },
                RunnerEvidence {
                    runner: "pytest".to_owned(),
                    exit_status: 0,
                    junit_paths: vec!["pytest.xml".to_owned()],
                },
            ],
            phases: Vec::new(),
            non_test_failures: Vec::new(),
        };
        let manifests = vec![(PathBuf::from("/ev"), manifest)];
        let active_runners = BTreeSet::from([Runner::Nextest, Runner::Vitest, Runner::Pytest]);
        let expected = BTreeMap::from([
            (
                UnitKey::new(Runner::Nextest, "goodfetch-engine"),
                BTreeSet::from(["goodfetch-engine::it ok".to_owned()]),
            ),
            (
                UnitKey::new(Runner::Vitest, "sdks/typescript/collie"),
                BTreeSet::from(["sdks/typescript/collie/tests/a.test.ts > ok".to_owned()]),
            ),
            (
                UnitKey::new(Runner::Pytest, "sdks/python/collie"),
                BTreeSet::from(["sdks/python/collie/tests/test_a.py::test_ok".to_owned()]),
            ),
            (
                UnitKey::new(Runner::Playwright, "website"),
                BTreeSet::from(["website/tests/docs.spec.ts › ok".to_owned()]),
            ),
        ]);
        let units = planned_units_for_members(
            "quick",
            &["goodfetch-engine".to_owned()],
            None,
            &active_runners,
            &manifests,
            &expected,
            &BTreeMap::new(),
        );
        assert!(units.contains(&UnitKey::new(Runner::Nextest, "goodfetch-engine")));
        assert!(units.contains(&UnitKey::new(Runner::Vitest, "sdks/typescript/collie")));
        assert!(units.contains(&UnitKey::new(Runner::Pytest, "sdks/python/collie")));
        assert!(
            !units.iter().any(|u| u.runner == "playwright"),
            "quick must never plan Playwright units: {units:?}"
        );
    }

    #[test]
    fn smoke_journeys_skips_non_smoke_members_with_zero_listed_tests() {
        let planned = BTreeSet::from([
            UnitKey::new(Runner::Nextest, "goodfetch-smoke-crate"),
            UnitKey::new(Runner::Nextest, "goodfetch-non-smoke-crate"),
        ]);
        let expected = BTreeMap::from([(
            UnitKey::new(Runner::Nextest, "goodfetch-smoke-crate"),
            BTreeSet::from([
                "goodfetch-smoke-crate::it journeys::j001::cli".to_owned(),
                "goodfetch-smoke-crate::it journeys::j002::cli".to_owned(),
            ]),
        )]);
        let observed = BTreeMap::from([(
            UnitKey::new(Runner::Nextest, "goodfetch-smoke-crate"),
            ObservedUnit {
                executed: BTreeSet::from([
                    "goodfetch-smoke-crate::it journeys::j001::cli".to_owned(),
                    "goodfetch-smoke-crate::it journeys::j002::cli".to_owned(),
                ]),
                skipped: BTreeSet::new(),
            },
        )]);
        let report = compare_inventory("smoke-journeys", Some(&planned), &expected, &observed);
        assert!(!report.has_violations(), "{report:?}");
        assert_eq!(report.ok_count, 2, "{report:?}");
        assert_eq!(report.zero_tests_count, 0, "{report:?}");
        assert_eq!(report.missing_tests_count, 0, "{report:?}");
    }

    #[test]
    fn parse_executable_excludes_skipped_and_todo_vitest_cases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("sdks/typescript/collie/tests/smoke.test.ts");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "// test").unwrap();
        let json = format!(
            r#"[
              {{"name":"J-002@sdk-typescript","file":"{f}","mode":"run","tags":["J-002"]}},
              {{"name":"filtered-out","file":"{f}","mode":"skip","tags":[]}},
              {{"name":"planned-todo","file":"{f}","mode":"todo","tags":[]}},
              {{"name":"legacy-no-mode","file":"{f}"}}
            ]"#,
            f = file.display()
        );
        let listed = parse_expected_listing(Runner::Vitest, root, json.as_bytes()).unwrap();
        let names: Vec<&str> = listed.iter().map(|t| t.test.as_str()).collect();
        assert_eq!(names, vec!["J-002@sdk-typescript", "legacy-no-mode"]);
    }

    #[test]
    fn playwright_listing_env_honors_explicit_prebuilt_zero_even_when_sitemap_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sitemap = root.join("target/docs-site/build/sitemap.xml");
        std::fs::create_dir_all(sitemap.parent().unwrap()).unwrap();
        std::fs::write(&sitemap, "<urlset/>").unwrap();

        let with_zero = playwright_listing_extra_env(root, "t2-suite", Some("0"));
        assert!(
            !with_zero
                .iter()
                .any(|&(k, _)| k == "GOODFETCH_DOCS_SITE_PREBUILT"),
            "explicit GOODFETCH_DOCS_SITE_PREBUILT=0 must not be overridden by post-hoc sitemap.xml: {with_zero:?}"
        );

        let with_unset = playwright_listing_extra_env(root, "t2-suite", None);
        assert!(
            with_unset.contains(&("GOODFETCH_DOCS_SITE_PREBUILT", "1")),
            "unset override should fall back to sitemap.xml on disk: {with_unset:?}"
        );

        let empty_dir = tempfile::tempdir().unwrap();
        let with_one = playwright_listing_extra_env(empty_dir.path(), "pre-merge", Some("1"));
        assert!(
            with_one.contains(&("GOODFETCH_DOCS_SITE_PREBUILT", "1")),
            "explicit GOODFETCH_DOCS_SITE_PREBUILT=1 must apply even without sitemap.xml: {with_one:?}"
        );
        let with_unset_missing = playwright_listing_extra_env(empty_dir.path(), "pre-merge", None);
        assert!(
            !with_unset_missing
                .iter()
                .any(|&(k, _)| k == "GOODFETCH_DOCS_SITE_PREBUILT"),
            "unset override without sitemap.xml must not set prebuilt: {with_unset_missing:?}"
        );
    }

    #[test]
    fn pytest_empty_suite_receipt_parses_as_zero_tests_without_zero_tests_executed_violation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let receipt = format!("{}\n", listing::PYTEST_EMPTY_RECEIPT);
        let listings_dir = root.join("listings");
        std::fs::create_dir_all(&listings_dir).unwrap();
        std::fs::write(listings_dir.join("pytest.txt"), &receipt).unwrap();

        let args = Arguments {
            step: "quick".to_owned(),
            members: Vec::new(),
            evidence_dirs: vec![root.join("ev")],
            listings_dir: Some(listings_dir),
            nextest_listing: None,
            vitest_listing: None,
            playwright_listing: None,
            pytest_listing: None,
            summary_file: None,
        };
        let mut env = Environment::of(&[]);
        env.root = root.to_path_buf();
        let bytes = load_listing_bytes(Runner::Pytest, &args, &env, &BTreeMap::new(), None)
            .unwrap()
            .expect("pytest.txt receipt must load");
        let listed = parse_expected_listing(Runner::Pytest, root, &bytes).unwrap();
        let names: Vec<&str> = listed.iter().map(|t| t.test.as_str()).collect();
        assert!(
            names.is_empty(),
            "pytest empty-suite receipt must parse as zero expected tests: {names:?}"
        );

        let report = compare_inventory("quick", None, &BTreeMap::new(), &BTreeMap::new());
        assert!(!report.has_violations(), "{report:?}");
        assert_eq!(report.zero_tests_count, 0, "{report:?}");
    }

    fn setup_quick_inventory_fixture(
        root: &Path,
        step: &str,
        manifest_json: &str,
        include_vitest_xml: bool,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let web_file = root.join("website/tests/home.test.ts");
        std::fs::create_dir_all(web_file.parent().unwrap()).unwrap();
        std::fs::write(&web_file, "// test").unwrap();

        let listings_dir = root.join("listings");
        std::fs::create_dir_all(&listings_dir).unwrap();
        std::fs::write(
            listings_dir.join("nextest.json"),
            br#"{
              "rust-suites": {
                "goodfetch-engine::it": {
                  "package-name": "goodfetch-engine",
                  "kind": "test",
                  "binary-name": "it",
                  "testcases": { "lease::holds": {} }
                }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            listings_dir.join("vitest.json"),
            format!(
                r#"[{{"name":"home > renders","file":"{f}"}},{{"name":"home > links","file":"{f}"}}]"#,
                f = web_file.display()
            ),
        )
        .unwrap();
        std::fs::write(
            listings_dir.join("pytest.txt"),
            b"sdks/python/collie/tests/test_smoke.py::test_ok\n",
        )
        .unwrap();

        let ev_dir = root.join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();
        std::fs::write(
            ev_dir.join("nextest.xml"),
            r#"<testsuites tests="1"><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="lease::holds"><failure message="timeout"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        if include_vitest_xml {
            std::fs::write(
                ev_dir.join("vitest.xml"),
                r#"<testsuites tests="0"><testsuite name="website/tests/home.test.ts" tests="0"/></testsuites>"#,
            )
            .unwrap();
        }
        std::fs::write(
            ev_dir.join("pytest.xml"),
            r#"<testsuites tests="1"><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.test_smoke" name="test_ok"><failure message="boom"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        std::fs::write(ev_dir.join("manifest.json"), manifest_json).unwrap();

        let summary_path = root.join(format!("{step}-summary.json"));
        (ev_dir, listings_dir, summary_path)
    }

    #[test]
    fn quick_upstream_nextest_abort_skips_unstarted_vitest_instead_of_zero_tests_executed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest_json = r#"{"schema_version":1,"invocation_id":"001-quick","step":"quick","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}"#;
        let (ev_dir, listings_dir, summary_path) =
            setup_quick_inventory_fixture(root, "quick", manifest_json, false);

        let args = Arguments {
            step: "quick".to_owned(),
            members: vec!["goodfetch-engine".to_owned(), "vitest:website".to_owned()],
            evidence_dirs: vec![ev_dir],
            listings_dir: Some(listings_dir),
            nextest_listing: None,
            vitest_listing: None,
            playwright_listing: None,
            pytest_listing: None,
            summary_file: Some(summary_path.clone()),
        };
        let mut env = Environment::of(&[]);
        env.root = root.to_path_buf();

        let passed = run_inner(&args, &env).unwrap();
        assert!(
            passed,
            "unstarted downstream vitest after nextest abort must not fail inventory as zero-tests-executed"
        );

        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
        assert_eq!(summary["zero_tests_count"], 0, "{summary}");
        assert_eq!(summary["ok_count"], 1, "{summary}");
        assert_eq!(
            summary["skipped_runners"],
            serde_json::json!([{
                "runner": "vitest",
                "upstream_runner": "nextest",
                "upstream_exit": 100
            }]),
            "{summary}"
        );

        let mut diag_report = compare_inventory("quick", None, &BTreeMap::new(), &BTreeMap::new());
        diag_report.skipped_runners.push(SkippedRunner {
            runner: "vitest",
            upstream_runner: "nextest".to_owned(),
            upstream_exit: 100,
        });
        let diag = diag_report.render_diagnostics().join("\n");
        assert!(
            diag.contains(
                "note[inventory] step=quick runner=vitest status=skipped-upstream-abort upstream_runner=nextest upstream_exit=100"
            ),
            "{diag}"
        );
        assert!(!diag.contains("zero-tests-executed"), "{diag}");
    }

    #[test]
    fn real_zero_tests_executed_still_fails_closed_for_green_executed_downstream_and_t2() {
        let cases: [(&str, &str, &str, bool, &[&str]); 4] = [
            (
                "green quick step missing vitest",
                "quick",
                r#"{"schema_version":1,"invocation_id":"001-quick","step":"quick","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}"#,
                false,
                &["goodfetch-engine", "vitest:website"],
            ),
            (
                "executed vitest runner with 0 tests",
                "quick",
                r#"{"schema_version":1,"invocation_id":"001-quick","step":"quick","exit_status":1,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]},{"runner":"vitest","exit_status":1,"junit_paths":["vitest.xml"]}],"non_test_failures":[]}"#,
                true,
                &["goodfetch-engine", "vitest:website"],
            ),
            (
                "downstream pytest failure does not excuse missing earlier vitest",
                "quick",
                r#"{"schema_version":1,"invocation_id":"001-quick","step":"quick","exit_status":1,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]},{"runner":"pytest","exit_status":1,"junit_paths":["pytest.xml"]}],"non_test_failures":[]}"#,
                false,
                &[
                    "goodfetch-engine",
                    "vitest:website",
                    "pytest:sdks/python/collie",
                ],
            ),
            (
                "t2-suite never skips unstarted vitest on nextest failure",
                "t2-suite",
                r#"{"schema_version":1,"invocation_id":"001-t2","step":"t2-suite","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}"#,
                false,
                &["goodfetch-engine", "vitest:website"],
            ),
        ];

        for (label, step, manifest_json, include_vitest_xml, members) in cases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let (ev_dir, listings_dir, summary_path) =
                setup_quick_inventory_fixture(root, step, manifest_json, include_vitest_xml);
            let args = Arguments {
                step: step.to_owned(),
                members: members.iter().map(|m| (*m).to_owned()).collect(),
                evidence_dirs: vec![ev_dir],
                listings_dir: Some(listings_dir),
                nextest_listing: None,
                vitest_listing: None,
                playwright_listing: None,
                pytest_listing: None,
                summary_file: Some(summary_path.clone()),
            };
            let mut env = Environment::of(&[]);
            env.root = root.to_path_buf();
            assert!(!run_inner(&args, &env).unwrap(), "{label} must fail closed");
            let summary: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
            assert_eq!(summary["zero_tests_count"], 1, "{label}: {summary}");
        }
    }

    #[test]
    fn non_aborted_manifest_with_downstream_runner_still_fails_closed_for_dropped_runner() {
        let cases: [(&str, &str, &str); 3] = [
            (
                "Case A: nextest(100) + vitest(0) with pytest dropped",
                r#"{"schema_version":1,"invocation_id":"001-pre-merge","step":"pre-merge","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]},{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]}],"non_test_failures":[]}"#,
                "pytest",
            ),
            (
                "Case B: nextest(100) + pytest(0) with vitest dropped",
                r#"{"schema_version":1,"invocation_id":"001-pre-merge","step":"pre-merge","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]},{"runner":"pytest","exit_status":0,"junit_paths":["pytest.xml"]}],"non_test_failures":[]}"#,
                "vitest",
            ),
            (
                "keep-going: nextest(100) + vitest(1) with pytest dropped",
                r#"{"schema_version":1,"invocation_id":"001-pre-merge","step":"pre-merge","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]},{"runner":"vitest","exit_status":1,"junit_paths":["vitest.xml"]}],"non_test_failures":[]}"#,
                "pytest",
            ),
        ];

        for (label, manifest_json, dropped_runner) in cases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let (ev_dir, listings_dir, summary_path) =
                setup_quick_inventory_fixture(root, "pre-merge", manifest_json, false);
            // Provide passing JUnit XML for vitest and pytest so the two
            // executed runners are clean and only the dropped runner has zero
            // observed tests.
            std::fs::write(
                ev_dir.join("vitest.xml"),
                r#"<testsuites tests="2"><testsuite name="website/tests/home.test.ts"><testcase classname="website/tests/home.test.ts" name="home &gt; renders"/><testcase classname="website/tests/home.test.ts" name="home &gt; links"/></testsuite></testsuites>"#,
            )
            .unwrap();
            std::fs::write(
                ev_dir.join("pytest.xml"),
                r#"<testsuites tests="1"><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.test_smoke" name="test_ok"/></testsuite></testsuites>"#,
            )
            .unwrap();

            let args = Arguments {
                step: "pre-merge".to_owned(),
                members: vec![
                    "goodfetch-engine".to_owned(),
                    "vitest:website".to_owned(),
                    "pytest:sdks/python/collie".to_owned(),
                ],
                evidence_dirs: vec![ev_dir],
                listings_dir: Some(listings_dir),
                nextest_listing: None,
                vitest_listing: None,
                playwright_listing: None,
                pytest_listing: None,
                summary_file: Some(summary_path.clone()),
            };
            let mut env = Environment::of(&[]);
            env.root = root.to_path_buf();

            assert!(
                !run_inner(&args, &env).unwrap(),
                "{label}: dropped {dropped_runner} must fail closed instead of skipped-upstream-abort"
            );
            let summary: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
            assert_eq!(summary["ok_count"], 2, "{label}: {summary}");
            assert_eq!(summary["zero_tests_count"], 1, "{label}: {summary}");
            assert!(
                summary.get("skipped_runners").is_none(),
                "{label}: must not emit skipped_runners: {summary}"
            );
            let zero_runners: Vec<&str> = summary["units"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|unit| unit["status"] == "zero-tests-executed")
                .map(|unit| unit["runner"].as_str().unwrap())
                .collect();
            assert_eq!(zero_runners, vec![dropped_runner], "{label}: {summary}");
        }
    }

    #[test]
    fn pre_merge_insta_abort_skips_unstarted_downstream_runners_unless_keep_going() {
        // Sequential fail-fast abort at `insta` (Rust stage order 0):
        // nextest and doctests passed, insta failed and stopped pre-merge before
        // vitest/pytest could start.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let abort_manifest = r#"{"schema_version":1,"invocation_id":"001-pre-merge","step":"pre-merge","exit_status":1,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]},{"runner":"doctests","exit_status":0,"junit_paths":[]},{"runner":"insta","exit_status":1,"junit_paths":[]}],"non_test_failures":["insta-unreferenced:1"]}"#;
        let (ev_dir, listings_dir, summary_path) =
            setup_quick_inventory_fixture(root, "pre-merge", abort_manifest, false);
        let args = Arguments {
            step: "pre-merge".to_owned(),
            members: vec![
                "goodfetch-engine".to_owned(),
                "vitest:website".to_owned(),
                "pytest:sdks/python/collie".to_owned(),
            ],
            evidence_dirs: vec![ev_dir],
            listings_dir: Some(listings_dir),
            nextest_listing: None,
            vitest_listing: None,
            playwright_listing: None,
            pytest_listing: None,
            summary_file: Some(summary_path.clone()),
        };
        let mut env = Environment::of(&[]);
        env.root = root.to_path_buf();

        assert!(
            run_inner(&args, &env).unwrap(),
            "sequential pre-merge insta abort must skip unstarted downstream runners instead of zero-tests-executed"
        );
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
        assert_eq!(summary["ok_count"], 1, "{summary}");
        assert_eq!(summary["zero_tests_count"], 0, "{summary}");
        assert_eq!(
            summary["skipped_runners"],
            serde_json::json!([
                {
                    "runner": "vitest",
                    "upstream_runner": "insta",
                    "upstream_exit": 1
                },
                {
                    "runner": "pytest",
                    "upstream_runner": "insta",
                    "upstream_exit": 1
                }
            ]),
            "{summary}"
        );

        // Keep-going mode where vitest still ran after insta failed: a dropped
        // pytest runner must still fail closed.
        let kg_dir = tempfile::tempdir().unwrap();
        let kg_root = kg_dir.path();
        let kg_manifest = r#"{"schema_version":1,"invocation_id":"002-pre-merge","step":"pre-merge","exit_status":1,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]},{"runner":"doctests","exit_status":0,"junit_paths":[]},{"runner":"insta","exit_status":1,"junit_paths":[]},{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]}],"non_test_failures":["insta-unreferenced:1"]}"#;
        let (kg_evidence_dir, kg_listings, kg_summary) =
            setup_quick_inventory_fixture(kg_root, "pre-merge", kg_manifest, false);
        std::fs::write(
            kg_evidence_dir.join("vitest.xml"),
            r#"<testsuites tests="2"><testsuite name="website/tests/home.test.ts"><testcase classname="website/tests/home.test.ts" name="home &gt; renders"/><testcase classname="website/tests/home.test.ts" name="home &gt; links"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let kg_args = Arguments {
            step: "pre-merge".to_owned(),
            members: vec![
                "goodfetch-engine".to_owned(),
                "vitest:website".to_owned(),
                "pytest:sdks/python/collie".to_owned(),
            ],
            evidence_dirs: vec![kg_evidence_dir],
            listings_dir: Some(kg_listings),
            nextest_listing: None,
            vitest_listing: None,
            playwright_listing: None,
            pytest_listing: None,
            summary_file: Some(kg_summary.clone()),
        };
        let mut kg_env = Environment::of(&[]);
        kg_env.root = kg_root.to_path_buf();

        assert!(
            !run_inner(&kg_args, &kg_env).unwrap(),
            "keep-going insta(1) + vitest(0) with pytest dropped must fail closed"
        );
        let kg_summary_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&kg_summary).unwrap()).unwrap();
        assert_eq!(kg_summary_json["ok_count"], 2, "{kg_summary_json}");
        assert_eq!(kg_summary_json["zero_tests_count"], 1, "{kg_summary_json}");
        assert!(
            kg_summary_json.get("skipped_runners").is_none(),
            "keep-going insta(1) + vitest(0) must not emit skipped_runners: {kg_summary_json}"
        );
    }
}
