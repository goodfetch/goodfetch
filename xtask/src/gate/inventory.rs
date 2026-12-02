//! Shadow-mode test inventory comparator (`E6`, #4325): compares expected test
//! counts from each runner's test listing (`runners::listing`) against observed
//! executed test cases in immutable per-invocation evidence manifests (`E1`) per
//! `(runner, member)` unit across nextest, Vitest, Playwright, and pytest.
//!
//! During Wave 1 this check runs strictly in shadow mode: it emits structured
//! `note[shadow-inventory]` diagnostic lines and an optional JSON summary, and
//! NEVER fails a gate step or changes a gate verdict.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use serde::Serialize;

use super::plan::UNOWNED;
use crate::affected::{Kind, WorkspaceMembers, strip_runner_prefix};
use crate::environment::Environment;
use crate::junit::{self, Ending, manifest::EvidenceManifest};
use crate::output;
use crate::runners::{
    Runner,
    listing::{self, Listed, Location},
};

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

/// Shadow inventory classification for one planned `(runner, member)` unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DiscrepancyKind {
    /// Expected == 0 (legitimate zero-test unit) or observed >= expected.
    Ok,
    /// Runner listing reported >0 tests, but JUnit recorded 0 executed cases.
    ZeroTestsExecuted,
    /// Runner listing reported >0 tests, and JUnit executed fewer than listed.
    MissingTests,
}

impl DiscrepancyKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::ZeroTestsExecuted => "zero-tests-executed",
            Self::MissingTests => "missing-tests",
        }
    }
}

/// Expected vs observed counts for one `(runner, member)` unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct InventoryEntry {
    pub(crate) runner: &'static str,
    pub(crate) member: String,
    pub(crate) expected: usize,
    pub(crate) observed: usize,
    pub(crate) status: DiscrepancyKind,
}

/// Aggregated shadow inventory report for a gate step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ShadowInventoryReport {
    pub(crate) step: String,
    pub(crate) units: Vec<InventoryEntry>,
    pub(crate) ok_count: usize,
    pub(crate) zero_tests_count: usize,
    pub(crate) missing_tests_count: usize,
}

impl ShadowInventoryReport {
    /// Discrepant units only (`ZeroTestsExecuted` or `MissingTests`).
    pub(crate) fn discrepancies(&self) -> impl Iterator<Item = &InventoryEntry> {
        self.units
            .iter()
            .filter(|entry| entry.status != DiscrepancyKind::Ok)
    }

    /// Formats structured `note[shadow-inventory]` diagnostic lines.
    pub(crate) fn render_diagnostics(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for entry in self.discrepancies() {
            lines.push(format!(
                "note[shadow-inventory] step={} runner={} member={} expected={} observed={} status={}",
                self.step,
                entry.runner,
                entry.member,
                entry.expected,
                entry.observed,
                entry.status.label(),
            ));
        }
        if !self.units.is_empty() {
            lines.push(format!(
                "note[shadow-inventory] step={} summary compared={} ok={} zero_tests={} missing={}",
                self.step,
                self.units.len(),
                self.ok_count,
                self.zero_tests_count,
                self.missing_tests_count,
            ));
        }
        lines
    }
}

/// CLI arguments for `xtask gate shadow-inventory`.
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
    /// Optional path to write the structured JSON shadow summary.
    #[arg(long)]
    summary_file: Option<PathBuf>,
}

/// Runs the shadow inventory check. Strictly shadow-only: never returns a
/// non-zero exit code or propagates listing/manifest errors as gate failures.
pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> ExitCode {
    if let Err(error) = run_inner(arguments, environment) {
        output::error(&format!(
            "note[shadow-inventory] step={} status=skipped reason={error:#}",
            arguments.step
        ));
    }
    ExitCode::SUCCESS
}

fn run_inner(arguments: &Arguments, environment: &Environment) -> Result<()> {
    let root = environment.root.as_path();
    let workspace_members = WorkspaceMembers::read(&environment.cargo, root).ok();

    let mut manifests = Vec::new();
    for dir in &arguments.evidence_dirs {
        let resolved = environment.path(dir);
        match crate::junit::manifest::read_manifest(&resolved) {
            Ok(manifest) => manifests.push((resolved, manifest)),
            Err(error) => {
                output::error(&format!(
                    "note[shadow-inventory] step={} status=manifest-unreadable dir={} reason={error:#}",
                    arguments.step,
                    resolved.display()
                ));
            }
        }
    }

    let raw_members: Vec<String> = arguments
        .members
        .iter()
        .flat_map(|s| s.split_whitespace())
        .filter(|s| !s.is_empty() && *s != "-")
        .map(str::to_owned)
        .collect();

    let requested_runners = determine_runners(&raw_members, workspace_members.as_ref(), &manifests);

    let mut expected: BTreeMap<UnitKey, usize> = BTreeMap::new();
    let mut listed_owners: BTreeMap<(Runner, String), String> = BTreeMap::new();

    for runner in requested_runners {
        let Some(bytes) = load_listing_bytes(runner, arguments, environment) else {
            continue;
        };
        match listing::parse(runner, root, &bytes) {
            Ok(listed) => {
                accumulate_expected(
                    runner,
                    &listed,
                    workspace_members.as_ref(),
                    &mut expected,
                    &mut listed_owners,
                );
            }
            Err(error) => {
                output::error(&format!(
                    "note[shadow-inventory] step={} runner={} status=listing-parse-error reason={error:#}",
                    arguments.step,
                    runner.name()
                ));
            }
        }
    }

    let observed =
        count_observed_from_manifests(workspace_members.as_ref(), &manifests, &listed_owners)?;

    let planned = if raw_members.is_empty() {
        None
    } else {
        Some(planned_units_for_members(
            &raw_members,
            workspace_members.as_ref(),
            &expected,
        ))
    };

    let report = compare_inventory(&arguments.step, planned.as_ref(), &expected, &observed);
    for line in report.render_diagnostics() {
        output::error(&line);
    }

    if let Some(summary_path) = &arguments.summary_file {
        let resolved = environment.path(summary_path);
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&report)
            .context("serializing shadow inventory summary")?;
        std::fs::write(&resolved, format!("{json}\n"))
            .with_context(|| format!("writing {}", resolved.display()))?;
    }

    Ok(())
}

/// Pure inventory comparison per `(runner, member)` unit.
///
/// - When `planned` is `Some`, evaluates every unit in `planned`.
/// - When `planned` is `None`, evaluates the union of keys in `expected` and `observed`.
/// - A unit with `expected == 0` is always classified [`DiscrepancyKind::Ok`],
///   never a false-positive missing-test discrepancy.
pub(crate) fn compare_inventory(
    step: &str,
    planned: Option<&BTreeSet<UnitKey>>,
    expected: &BTreeMap<UnitKey, usize>,
    observed: &BTreeMap<UnitKey, usize>,
) -> ShadowInventoryReport {
    let keys: BTreeSet<UnitKey> = match planned {
        Some(set) => set.clone(),
        None => expected.keys().chain(observed.keys()).cloned().collect(),
    };

    let mut units = Vec::with_capacity(keys.len());
    let mut ok_count = 0;
    let mut zero_tests_count = 0;
    let mut missing_tests_count = 0;

    for key in keys {
        let exp = expected.get(&key).copied().unwrap_or(0);
        let obs = observed.get(&key).copied().unwrap_or(0);
        let status = if exp == 0 || obs >= exp {
            ok_count += 1;
            DiscrepancyKind::Ok
        } else if obs == 0 {
            zero_tests_count += 1;
            DiscrepancyKind::ZeroTestsExecuted
        } else {
            missing_tests_count += 1;
            DiscrepancyKind::MissingTests
        };
        units.push(InventoryEntry {
            runner: key.runner,
            member: key.member,
            expected: exp,
            observed: obs,
            status,
        });
    }

    ShadowInventoryReport {
        step: step.to_owned(),
        units,
        ok_count,
        zero_tests_count,
        missing_tests_count,
    }
}

/// Maps parsed runner listings into expected test counts per `(runner, member)`
/// and records `(runner, test_id) -> member` for JUnit fallback attribution.
pub(crate) fn accumulate_expected(
    runner: Runner,
    listed: &[Listed],
    members: Option<&WorkspaceMembers>,
    expected: &mut BTreeMap<UnitKey, usize>,
    listed_owners: &mut BTreeMap<(Runner, String), String>,
) {
    for item in listed {
        let member = member_for_location(runner, &item.location, members);
        let key = UnitKey::new(runner, member.clone());
        *expected.entry(key).or_insert(0) += 1;
        listed_owners.insert((runner, item.test.as_str().to_owned()), member);
    }
}

/// Counts observed executed (passed or failed, excluding skipped) test cases
/// across immutable per-invocation evidence manifests per `(runner, member)`.
pub(crate) fn count_observed_from_manifests(
    members: Option<&WorkspaceMembers>,
    manifests: &[(PathBuf, EvidenceManifest)],
    listed_owners: &BTreeMap<(Runner, String), String>,
) -> Result<BTreeMap<UnitKey, usize>> {
    let mut observed: BTreeMap<UnitKey, usize> = BTreeMap::new();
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
                    if case.ending == Ending::Skipped {
                        continue;
                    }
                    let member = member_for_junit_case(runner, case, members, listed_owners);
                    let key = UnitKey::new(runner, member);
                    *observed.entry(key).or_insert(0) += 1;
                }
            }
        }
    }
    Ok(observed)
}

fn member_for_location(
    runner: Runner,
    location: &Location,
    members: Option<&WorkspaceMembers>,
) -> String {
    match location {
        Location::Target { package, .. } => package.clone(),
        Location::File(Some(path)) => member_for_file(runner, path, members),
        Location::File(None) => UNOWNED.to_owned(),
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
    // Fallback when workspace metadata is unavailable (e.g. standalone unit tests):
    // infer package folder from standard repo prefixes or parent directory.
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

fn planned_units_for_members(
    raw_members: &[String],
    members: Option<&WorkspaceMembers>,
    expected: &BTreeMap<UnitKey, usize>,
) -> BTreeSet<UnitKey> {
    let kinds: BTreeMap<String, Kind> = members.map(|ws| ws.all().collect()).unwrap_or_default();
    let mut units = BTreeSet::new();
    for raw in raw_members {
        if raw == UNOWNED {
            for runner in [Runner::Vitest, Runner::Playwright, Runner::Pytest] {
                let key = UnitKey::new(runner, UNOWNED);
                if expected.contains_key(&key) {
                    units.insert(key);
                }
            }
            continue;
        }
        if let Some(krate) = raw.strip_prefix("nextest:") {
            units.insert(UnitKey::new(Runner::Nextest, krate));
            continue;
        }
        if let Some(folder) = raw.strip_prefix("ts:") {
            units.insert(UnitKey::new(Runner::Vitest, folder));
            let pw = UnitKey::new(Runner::Playwright, folder);
            if expected.contains_key(&pw) {
                units.insert(pw);
            }
            continue;
        }
        if let Some(folder) = raw.strip_prefix("vitest:") {
            units.insert(UnitKey::new(Runner::Vitest, folder));
            continue;
        }
        if let Some(folder) = raw.strip_prefix("playwright:") {
            units.insert(UnitKey::new(Runner::Playwright, folder));
            continue;
        }
        if let Some(folder) = raw.strip_prefix("pytest:") {
            units.insert(UnitKey::new(Runner::Pytest, folder));
            continue;
        }
        match kinds.get(raw) {
            Some(Kind::Crate) => {
                units.insert(UnitKey::new(Runner::Nextest, raw.clone()));
            }
            Some(Kind::TypeScript) => {
                units.insert(UnitKey::new(Runner::Vitest, raw.clone()));
                let pw = UnitKey::new(Runner::Playwright, raw.clone());
                if expected.contains_key(&pw) {
                    units.insert(pw);
                }
            }
            Some(Kind::Python) => {
                units.insert(UnitKey::new(Runner::Pytest, raw.clone()));
            }
            None => {
                // Unknown member in minimal fixture: match any runner present in expected,
                // or default to nextest for crate-like names without `/`.
                let mut matched = false;
                for runner in Runner::ALL {
                    let key = UnitKey::new(runner, raw.clone());
                    if expected.contains_key(&key) {
                        units.insert(key);
                        matched = true;
                    }
                }
                if !matched {
                    let fallback = if raw.contains('/') {
                        if raw.contains("python") {
                            Runner::Pytest
                        } else {
                            Runner::Vitest
                        }
                    } else {
                        Runner::Nextest
                    };
                    units.insert(UnitKey::new(fallback, raw.clone()));
                }
            }
        }
    }
    units
}

fn determine_runners(
    raw_members: &[String],
    members: Option<&WorkspaceMembers>,
    manifests: &[(PathBuf, EvidenceManifest)],
) -> BTreeSet<Runner> {
    let mut runners = BTreeSet::new();
    for (_, manifest) in manifests {
        for r in &manifest.runners {
            if let Some(runner) = Runner::from_name(&r.runner) {
                runners.insert(runner);
            }
        }
    }
    let kinds: BTreeMap<String, Kind> = members.map(|ws| ws.all().collect()).unwrap_or_default();
    for raw in raw_members {
        if raw.starts_with("nextest:") {
            runners.insert(Runner::Nextest);
        } else if raw.starts_with("ts:") {
            runners.insert(Runner::Vitest);
            runners.insert(Runner::Playwright);
        } else if raw.starts_with("vitest:") {
            runners.insert(Runner::Vitest);
        } else if raw.starts_with("playwright:") {
            runners.insert(Runner::Playwright);
        } else if raw.starts_with("pytest:") {
            runners.insert(Runner::Pytest);
        } else if raw == UNOWNED {
            runners.insert(Runner::Vitest);
            runners.insert(Runner::Playwright);
            runners.insert(Runner::Pytest);
        } else {
            match kinds.get(raw) {
                Some(Kind::Crate) => {
                    runners.insert(Runner::Nextest);
                }
                Some(Kind::TypeScript) => {
                    runners.insert(Runner::Vitest);
                    runners.insert(Runner::Playwright);
                }
                Some(Kind::Python) => {
                    runners.insert(Runner::Pytest);
                }
                None => {
                    runners.extend(Runner::ALL);
                }
            }
        }
    }
    if runners.is_empty() {
        runners.extend(Runner::ALL);
    }
    runners
}

fn load_listing_bytes(
    runner: Runner,
    arguments: &Arguments,
    environment: &Environment,
) -> Option<Vec<u8>> {
    let explicit = match runner {
        Runner::Nextest => arguments.nextest_listing.as_ref(),
        Runner::Vitest => arguments.vitest_listing.as_ref(),
        Runner::Playwright => arguments.playwright_listing.as_ref(),
        Runner::Pytest => arguments.pytest_listing.as_ref(),
    };
    if let Some(path) = explicit {
        let resolved = environment.path(path);
        return match std::fs::read(&resolved) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                output::error(&format!(
                    "note[shadow-inventory] step={} runner={} status=listing-unavailable path={} reason={error}",
                    arguments.step,
                    runner.name(),
                    resolved.display()
                ));
                None
            }
        };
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
            return std::fs::read(&path).ok();
        }
        return None;
    }
    // Live listing fallback for real workspace runs: run only when tool is present.
    let root = environment.root.as_path();
    let ci = std::env::var_os("CI").is_some_and(|v| !v.is_empty());
    let (cargo_profile, nextest_profile) = nextest_profiles_for_step(&arguments.step, ci);
    match listing::output_with_nextest_profile(
        runner,
        root,
        &environment.cargo,
        cargo_profile,
        nextest_profile,
        None,
        None,
    ) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            output::error(&format!(
                "note[shadow-inventory] step={} runner={} status=listing-unavailable reason={error:#}",
                arguments.step,
                runner.name()
            ));
            None
        }
    }
}

/// Maps a gate step name and CI flag to `(cargo_profile, nextest_profile)`,
/// matching `justfile`'s `test_profile` (`ci-test` in CI, `test` locally) and
/// `.config/nextest.toml`'s suite profiles.
fn nextest_profiles_for_step(step: &str, ci: bool) -> (Option<&'static str>, Option<&'static str>) {
    let cargo_profile = if ci { Some("ci-test") } else { Some("test") };
    let nextest_profile = match step {
        "t2-suite" => Some("t2"),
        "pre-merge" => Some("ci"),
        "quick" => Some("quick"),
        "smoke-journeys" => Some("smoke"),
        _ => None,
    };
    (cargo_profile, nextest_profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_expected_four_runners(
        root: &std::path::Path,
    ) -> (BTreeMap<UnitKey, usize>, BTreeMap<(Runner, String), String>) {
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
            let listed = listing::parse(runner, root, bytes).unwrap();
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
        let observed = count_observed_from_manifests(None, &[(ev, manifest)], &owners).unwrap();

        let mut planned: BTreeSet<UnitKey> = expected.keys().cloned().collect();
        planned.insert(UnitKey::new(Runner::Nextest, "goodfetch-types-empty"));

        let report = compare_inventory("t2-suite", Some(&planned), &expected, &observed);
        assert_eq!(report.ok_count, 3, "{report:?}");
        assert_eq!(report.zero_tests_count, 2, "{report:?}");
        assert_eq!(report.missing_tests_count, 1, "{report:?}");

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
            by_key[&("vitest", "sdks/typescript/foxhound")].status,
            DiscrepancyKind::MissingTests
        );
        assert_eq!(
            by_key[&("playwright", "website")].status,
            DiscrepancyKind::Ok
        );
        assert_eq!(
            by_key[&("pytest", "sdks/python/foxhound")].status,
            DiscrepancyKind::ZeroTestsExecuted
        );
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
            ("smoke-journeys", Some("smoke")),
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
        let runners = determine_runners(&raw, None, &[]);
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
            1,
        )]);
        let units = planned_units_for_members(&raw, None, &expected);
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
    fn smoke_journeys_skips_non_smoke_members_with_zero_listed_tests() {
        // Under `--profile smoke`, only smoke-tagged crates list tests; non-smoke
        // workspace members have 0 listed tests and must classify as Ok.
        let planned = BTreeSet::from([
            UnitKey::new(Runner::Nextest, "goodfetch-smoke-crate"),
            UnitKey::new(Runner::Nextest, "goodfetch-non-smoke-crate"),
        ]);
        let expected =
            BTreeMap::from([(UnitKey::new(Runner::Nextest, "goodfetch-smoke-crate"), 2)]);
        let observed =
            BTreeMap::from([(UnitKey::new(Runner::Nextest, "goodfetch-smoke-crate"), 2)]);
        let report = compare_inventory("smoke-journeys", Some(&planned), &expected, &observed);
        assert_eq!(report.ok_count, 2, "{report:?}");
        assert_eq!(report.zero_tests_count, 0, "{report:?}");
        assert_eq!(report.missing_tests_count, 0, "{report:?}");
    }
}
