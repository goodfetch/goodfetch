//! Lightweight T3 verification passes for Phases 3 (`journeys`) and 6
//! (`conformance`) over Phases 1–2's JUnit XMLs, Journey result documents
//! (`target/result-documents/`), and Client conformance case logs
//! (`target/case-logs/`).
//!
//! Eliminates 100% duplicate test execution across T3 phases while preserving
//! full coverage verification: every Journey and Conformance test executes
//! once in Phases 1 (`nextest-t3`) and 2 (`ts-python`), and these commands
//! prove completeness, pass status, and artifact validity.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous and reads host fs directly; blocking-fs bans target async/product crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use goodfetch_protocol::case_log::CaseLogEntry;
use goodfetch_protocol::journey::{Journey, Status};
use goodfetch_protocol::result_document::{self, JourneyOutcome, LoadedDocument};
use serde::Deserialize;

use super::store_fs::{collect_regular_files_checked, ensure_real_dir};
use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::journeys::{self, listing_file};
use crate::junit::{self, Ending};
use crate::output;
use crate::quarantine;
use crate::runners::Runner;

/// CLI arguments for `xtask gate t3 verify-journeys`.
#[derive(clap::Args)]
pub(crate) struct VerifyJourneysArguments {
    /// Folder containing the four runners' listings (`xtask journeys listings`).
    #[arg(long)]
    listings: PathBuf,
    /// One or more JUnit directories from Phases 1–2 (`target/t3-junit/nextest-t3`,
    /// `target/t3-junit/ts-python`).
    #[arg(long = "junit")]
    junit: Vec<PathBuf>,
    /// Folder holding Journey result documents (`target/result-documents/`).
    #[arg(long)]
    result_documents: Option<PathBuf>,
    /// Fail when an executed active Journey variant has no result document on disk.
    #[arg(long)]
    require_result_documents: bool,
}

/// CLI arguments for `xtask gate t3 verify-conformance`.
#[derive(clap::Args)]
pub(crate) struct VerifyConformanceArguments {
    /// Folder containing the four runners' listings (`xtask journeys listings`).
    #[arg(long)]
    listings: PathBuf,
    /// One or more JUnit directories from Phases 1–2 (`target/t3-junit/nextest-t3`,
    /// `target/t3-junit/ts-python`).
    #[arg(long = "junit")]
    junit: Vec<PathBuf>,
    /// Folder holding Client conformance case logs (`target/case-logs/`).
    #[arg(long)]
    case_logs: Option<PathBuf>,
    /// Fail when any of `nextest.jsonl`, `vitest.jsonl`, or `pytest.jsonl` is
    /// missing or empty.
    #[arg(long)]
    require_case_logs: bool,
}

#[derive(Default)]
struct JunitIndex {
    nextest: BTreeMap<String, Ending>,
    vitest: BTreeMap<String, Ending>,
    pytest: BTreeMap<String, Ending>,
    playwright: BTreeMap<String, Ending>,
    xml_files: usize,
}

fn workspace_roots(root: &Path) -> [PathBuf; 2] {
    [root.to_path_buf(), crate::tree::normalize_path(root)]
}

fn normalize_vitest_file(raw: &str, roots: &[PathBuf]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let rel = if path.is_absolute() {
        roots
            .iter()
            .find_map(|r| crate::tree::strip_normalized_prefix(r, path))
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let rel = crate::tree::slashed(&rel);
    let mut normalized = rel.as_str();
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped;
    }
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

impl JunitIndex {
    fn has_xml_files(&self) -> bool {
        self.xml_files > 0
    }

    fn verify_rust_conformance(
        &self,
        quarantined: &BTreeSet<(Runner, String)>,
        findings: &mut Vec<Finding>,
    ) -> usize {
        let mut verified = 0_usize;
        for bucket in &RUST_CONFORMANCE_BUCKETS {
            let mut seen = 0_usize;
            let mut passed = 0_usize;
            for (test_id, &ending) in &self.nextest {
                if !(bucket.matches)(test_id) {
                    continue;
                }
                if is_quarantined(quarantined, "nextest", test_id) {
                    continue;
                }
                seen += 1;
                match ending {
                    Ending::Passed => passed += 1,
                    Ending::Failed => findings.push(Finding::new(
                        "failed-conformance-test",
                        test_id.clone(),
                        format!(
                            "Rust conformance test in `{}` failed in Phase 1 JUnit",
                            bucket.label
                        ),
                    )),
                    Ending::Skipped => findings.push(Finding::new(
                        "skipped-conformance-test",
                        test_id.clone(),
                        format!(
                            "Rust conformance test in `{}` was skipped in Phase 1 JUnit",
                            bucket.label
                        ),
                    )),
                }
            }
            if passed == 0 {
                let detail = if seen == 0 {
                    format!("no tests from `{}` appeared in Phase 1 JUnit", bucket.label)
                } else {
                    format!(
                        "no passing tests from `{}` appeared in Phase 1 JUnit ({seen} matched, 0 passed)",
                        bucket.label
                    )
                };
                findings.push(Finding::new(
                    "missing-conformance-suite",
                    bucket.label,
                    detail,
                ));
            }
            verified += passed;
        }
        verified
    }

    fn load(root: &Path, dirs: &[PathBuf]) -> Result<Self> {
        let mut index = Self::default();
        let roots = workspace_roots(root);
        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            let canonical = ensure_real_dir(dir)?;
            let mut files = Vec::new();
            collect_regular_files_checked(&canonical, &canonical, &mut files)?;
            files.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (rel, full) in files {
                let normalized = rel.replace('\\', "/");
                if normalized.starts_with("raw-attempts/") || normalized.contains("/raw-attempts/")
                {
                    continue;
                }
                if !Path::new(&normalized)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
                {
                    continue;
                }
                let runner = junit::infer_runner(&full);
                let text = std::fs::read_to_string(&full)
                    .with_context(|| format!("reading JUnit XML {}", full.display()))?;
                let cases = junit::test_cases(runner, &text)
                    .with_context(|| format!("parsing JUnit XML {}", full.display()))?;
                index.xml_files += 1;
                for case in cases {
                    match runner {
                        "nextest" => merge_ending(&mut index.nextest, case.test, case.ending),
                        "vitest" => {
                            if let Some(file) = normalize_vitest_file(&case.classname, &roots) {
                                let full_id = format!("{file} > {}", case.test);
                                merge_ending(&mut index.vitest, full_id, case.ending);
                            }
                        }
                        "pytest" => merge_ending(&mut index.pytest, case.test, case.ending),
                        "playwright" => merge_ending(&mut index.playwright, case.test, case.ending),
                        _ => {}
                    }
                }
            }
        }
        Ok(index)
    }

    fn lookup(&self, runner: &str, test_id: &str) -> Option<Ending> {
        match runner {
            "nextest" => self.nextest.get(test_id).copied(),
            "vitest" => self.vitest.get(test_id).copied(),
            "pytest" => self.pytest.get(test_id).copied(),
            "playwright" => self.playwright.get(test_id).copied(),
            _ => None,
        }
    }
}

fn merge_ending(map: &mut BTreeMap<String, Ending>, key: String, incoming: Ending) {
    map.entry(key)
        .and_modify(|existing| {
            // Failed always dominates; Passed dominates Skipped when a test ran in
            // another XML file.
            *existing = match (*existing, incoming) {
                (Ending::Failed, _) | (_, Ending::Failed) => Ending::Failed,
                (Ending::Passed, _) | (_, Ending::Passed) => Ending::Passed,
                (Ending::Skipped, Ending::Skipped) => Ending::Skipped,
            };
        })
        .or_insert(incoming);
}

fn quarantined_ids(root: &Path) -> BTreeSet<(Runner, String)> {
    quarantine::read(root)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.runner, entry.test.as_str().to_owned()))
        .collect()
}

fn is_quarantined(quarantined: &BTreeSet<(Runner, String)>, runner: &str, test_id: &str) -> bool {
    let parsed = match runner {
        "nextest" => Runner::Nextest,
        "vitest" => Runner::Vitest,
        "playwright" => Runner::Playwright,
        "pytest" => Runner::Pytest,
        _ => return false,
    };
    if quarantined.contains(&(parsed, test_id.to_owned())) {
        return true;
    }
    if parsed == Runner::Vitest
        && let Some((_, tail)) = test_id.split_once(" > ")
    {
        return quarantined.contains(&(parsed, tail.to_owned()));
    }
    false
}

/// Verifies every active automated Journey variant ran and passed in Phases 1–2
/// JUnit XMLs and validates Journey result documents under `result_documents`.
pub(crate) fn run_verify_journeys(
    args: &VerifyJourneysArguments,
    environment: &Environment,
) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let listings = environment.path(&args.listings);
    let junit_dirs: Vec<PathBuf> = args.junit.iter().map(|p| environment.path(p)).collect();
    let result_docs_dir = args.result_documents.as_ref().map(|p| environment.path(p));

    let journeys = journeys::working_journeys(root)?;
    let active_by_id: BTreeMap<&str, &Journey> = journeys
        .iter()
        .filter(|j| j.status == Status::Active)
        .map(|j| (j.id.as_str(), j))
        .collect();
    let carriers = journeys::variant_tests(root, &listings)?;
    let index = JunitIndex::load(root, &junit_dirs)?;
    let quarantined = quarantined_ids(root);

    let mut findings = Vec::new();
    let mut verified_variants = 0_usize;
    let mut verified_documents = 0_usize;

    if index.xml_files == 0 {
        findings.push(Finding::new(
            "missing-junit",
            "t3-journeys",
            "no JUnit XML files found in Phases 1-2 directories; cannot verify Journey execution",
        ));
    } else {
        for (variant_id, tests) in &carriers {
            let Some((journey_id, _surface)) = variant_id.split_once('@') else {
                continue;
            };
            let Some(&journey) = active_by_id.get(journey_id) else {
                continue;
            };
            let mut all_quarantined = true;
            for (runner, test_id) in tests {
                if is_quarantined(&quarantined, runner, test_id) {
                    continue;
                }
                all_quarantined = false;
                match index.lookup(runner, test_id) {
                    Some(Ending::Passed) => {}
                    Some(Ending::Failed) => findings.push(Finding::new(
                        "failed-journey-test",
                        variant_id.clone(),
                        format!("{runner} test `{test_id}` failed in Phases 1-2 JUnit"),
                    )),
                    Some(Ending::Skipped) => findings.push(Finding::new(
                        "skipped-journey-test",
                        variant_id.clone(),
                        format!("{runner} test `{test_id}` was skipped in Phases 1-2 JUnit"),
                    )),
                    None => findings.push(Finding::new(
                        "missing-journey-test",
                        variant_id.clone(),
                        format!("{runner} test `{test_id}` did not appear in Phases 1-2 JUnit"),
                    )),
                }
            }
            if !all_quarantined {
                verified_variants += 1;
            }
            if let Some(docs_dir) = &result_docs_dir {
                let doc_path = docs_dir.join(format!("{variant_id}.json"));
                if doc_path.is_file() {
                    match validate_journey_document(&doc_path, variant_id, journey) {
                        Ok(()) => verified_documents += 1,
                        Err(detail) => findings.push(Finding::new(
                            "invalid-result-document",
                            variant_id.clone(),
                            detail,
                        )),
                    }
                } else if args.require_result_documents && !all_quarantined {
                    findings.push(Finding::new(
                        "missing-result-document",
                        variant_id.clone(),
                        format!(
                            "expected result document `{}` was not written by Phases 1-2",
                            doc_path.display()
                        ),
                    ));
                }
            }
        }
    }

    output::line(&format!(
        "verified_variants={verified_variants}\nverified_documents={verified_documents}\nfindings={}",
        findings.len()
    ));
    Ok(check::report(&findings))
}

fn validate_journey_document(
    path: &Path,
    variant_id: &str,
    journey: &Journey,
) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let loaded = result_document::read(&bytes).map_err(|e| e.to_string())?;
    let LoadedDocument::Journey(doc) = loaded else {
        return Err("expected a journey result document, found conformance document".to_owned());
    };
    let validated =
        result_document::read_journey_document(doc, journey).map_err(|e| e.to_string())?;
    let named = format!(
        "{}@{}",
        validated.facts().journey_id,
        validated.facts().surface
    );
    if named != variant_id {
        return Err(format!("document names `{named}`, not `{variant_id}`"));
    }
    match validated.outcome() {
        JourneyOutcome::Proved => Ok(()),
        JourneyOutcome::Failed => Err("journey result document outcome is `failed`".to_owned()),
    }
}

#[derive(Deserialize)]
struct ListedVitest {
    name: String,
    file: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
struct ListedPytestFile {
    tests: Vec<ListedPytest>,
}

#[derive(Deserialize)]
struct ListedPytest {
    id: String,
    #[serde(default)]
    client_case: Vec<serde_json::Value>,
    #[serde(default)]
    skipped: bool,
}

struct RustConformanceBucket {
    label: &'static str,
    matches: fn(&str) -> bool,
}

const RUST_CONFORMANCE_BUCKETS: [RustConformanceBucket; 5] = [
    RustConformanceBucket {
        label: "goodfetch-conformance::it",
        matches: |id| id.starts_with("goodfetch-conformance::it "),
    },
    RustConformanceBucket {
        label: "goodfetch-mcp",
        matches: |id| id.starts_with("goodfetch-mcp ") || id.starts_with("goodfetch-mcp::"),
    },
    RustConformanceBucket {
        label: "goodfetch-collie::it client_conformance",
        matches: |id| id.starts_with("goodfetch-collie::it client_conformance::"),
    },
    RustConformanceBucket {
        label: "goodfetch-foxhound::it client_conformance",
        matches: |id| id.starts_with("goodfetch-foxhound::it client_conformance::"),
    },
    RustConformanceBucket {
        label: "goodfetch-collie-client::it",
        matches: |id| id.starts_with("goodfetch-collie-client::it "),
    },
];

/// Verifies every Rust, TypeScript, and Python conformance suite ran and passed
/// in Phases 1–2 JUnit XMLs and validates Client conformance case logs under
/// `case_logs`.
pub(crate) fn run_verify_conformance(
    args: &VerifyConformanceArguments,
    environment: &Environment,
) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let listings = environment.path(&args.listings);
    let junit_dirs: Vec<PathBuf> = args.junit.iter().map(|p| environment.path(p)).collect();
    let case_logs_dir = args.case_logs.as_ref().map(|p| environment.path(p));

    let index = JunitIndex::load(root, &junit_dirs)?;
    let quarantined = quarantined_ids(root);
    let mut findings = Vec::new();
    let mut verified_tests = 0_usize;

    if index.has_xml_files() {
        verified_tests += index.verify_rust_conformance(&quarantined, &mut findings);
        verified_tests +=
            verify_vitest_conformance(root, &listings, &index, &quarantined, &mut findings)?;
        verified_tests +=
            verify_pytest_conformance(&listings, &index, &quarantined, &mut findings)?;
    } else {
        findings.push(Finding::new(
            "missing-junit",
            "t3-conformance",
            "no JUnit XML files found in Phases 1-2 directories; cannot verify conformance execution",
        ));
    }

    let verified_case_log_entries = match &case_logs_dir {
        Some(dir) => verify_case_logs(dir, args.require_case_logs, &mut findings)?,
        None => 0,
    };

    output::line(&format!(
        "verified_conformance_tests={verified_tests}\nverified_case_log_entries={verified_case_log_entries}\nfindings={}",
        findings.len()
    ));
    Ok(check::report(&findings))
}

fn verify_vitest_conformance(
    root: &Path,
    listings: &Path,
    index: &JunitIndex,
    quarantined: &BTreeSet<(Runner, String)>,
    findings: &mut Vec<Finding>,
) -> Result<usize> {
    let vitest_path = listings.join(listing_file(Runner::Vitest));
    let vitest_bytes = std::fs::read(&vitest_path)
        .with_context(|| format!("reading {}", vitest_path.display()))?;
    let vitest_listed: Vec<ListedVitest> = serde_json::from_slice(&vitest_bytes)
        .with_context(|| format!("parsing {}", vitest_path.display()))?;
    let roots = workspace_roots(root);
    let mut verified = 0_usize;
    for item in vitest_listed {
        if matches!(item.mode.as_deref(), Some("skip" | "todo")) {
            continue;
        }
        let Some(rel) = normalize_vitest_file(&item.file, &roots) else {
            continue;
        };
        let is_mcp = rel.starts_with("conformance/mcp/tests/");
        let is_client_case = rel.starts_with("sdks/typescript/")
            && item.tags.iter().any(|t| t.starts_with("client_case/"));
        if !is_mcp && !is_client_case {
            continue;
        }
        let full_id = format!("{rel} > {}", item.name);
        if is_quarantined(quarantined, "vitest", &full_id)
            || is_quarantined(quarantined, "vitest", &item.name)
        {
            continue;
        }
        verified += 1;
        match index.lookup("vitest", &full_id) {
            Some(Ending::Passed) => {}
            Some(Ending::Failed) => findings.push(Finding::new(
                "failed-conformance-test",
                full_id,
                "TypeScript conformance test failed in Phase 2 Vitest JUnit",
            )),
            Some(Ending::Skipped) => findings.push(Finding::new(
                "skipped-conformance-test",
                full_id,
                "TypeScript conformance test was skipped in Phase 2 Vitest JUnit",
            )),
            None => findings.push(Finding::new(
                "missing-conformance-test",
                full_id,
                "TypeScript conformance test did not appear in Phase 2 Vitest JUnit",
            )),
        }
    }
    Ok(verified)
}

fn verify_pytest_conformance(
    listings: &Path,
    index: &JunitIndex,
    quarantined: &BTreeSet<(Runner, String)>,
    findings: &mut Vec<Finding>,
) -> Result<usize> {
    let pytest_path = listings.join(listing_file(Runner::Pytest));
    let pytest_bytes = std::fs::read(&pytest_path)
        .with_context(|| format!("reading {}", pytest_path.display()))?;
    let pytest_listed: ListedPytestFile = serde_json::from_slice(&pytest_bytes)
        .with_context(|| format!("parsing {}", pytest_path.display()))?;
    let mut verified = 0_usize;
    for item in pytest_listed.tests {
        if item.skipped {
            continue;
        }
        let is_mcp = item.id.starts_with("conformance/mcp/python/");
        let is_client_case = item.id.starts_with("sdks/python/") && !item.client_case.is_empty();
        if !is_mcp && !is_client_case {
            continue;
        }
        if is_quarantined(quarantined, "pytest", &item.id) {
            continue;
        }
        verified += 1;
        match index.lookup("pytest", &item.id) {
            // Runtime pytest.skip inside a test body is legitimate for
            // platform-gated cases; only missing/failed fail here.
            Some(Ending::Passed | Ending::Skipped) => {}
            Some(Ending::Failed) => findings.push(Finding::new(
                "failed-conformance-test",
                item.id,
                "Python conformance test failed in Phase 2 pytest JUnit",
            )),
            None => findings.push(Finding::new(
                "missing-conformance-test",
                item.id,
                "Python conformance test did not appear in Phase 2 pytest JUnit",
            )),
        }
    }
    Ok(verified)
}

fn verify_case_logs(
    dir: &Path,
    require_case_logs: bool,
    findings: &mut Vec<Finding>,
) -> Result<usize> {
    let mut total_entries = 0_usize;
    for file_name in ["nextest.jsonl", "vitest.jsonl", "pytest.jsonl"] {
        let path = dir.join(file_name);
        if !path.is_file() {
            if require_case_logs {
                findings.push(Finding::new(
                    "missing-case-log",
                    file_name,
                    format!(
                        "expected Client conformance case log `{}` was not written",
                        path.display()
                    ),
                ));
            }
            continue;
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("reading case log {}", path.display()))?;
        let mut entries = 0_usize;
        for (line_idx, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<CaseLogEntry>(line) {
                Ok(entry) => {
                    entries += 1;
                    for chk in &entry.checks {
                        if !chk.passed {
                            findings.push(Finding::new(
                                "failed-case-log-check",
                                format!("{file_name}:{} ({})", line_idx + 1, entry.case),
                                format!("case check `{}` failed", chk.name),
                            ));
                        }
                    }
                }
                Err(err) => {
                    findings.push(Finding::new(
                        "invalid-case-log",
                        format!("{file_name}:{}", line_idx + 1),
                        format!("invalid CaseLogEntry JSON: {err}"),
                    ));
                }
            }
        }
        if entries == 0 && require_case_logs {
            findings.push(Finding::new(
                "empty-case-log",
                file_name,
                format!(
                    "Client conformance case log `{}` contains zero entries",
                    path.display()
                ),
            ));
        }
        total_entries += entries;
    }
    Ok(total_entries)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{JunitIndex, normalize_vitest_file, workspace_roots};
    use crate::junit::Ending;

    #[test]
    fn junit_index_vitest_requires_non_empty_normalized_classname_without_bare_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let junit_dir = dir.path().join("ts-python");
        std::fs::create_dir_all(&junit_dir).unwrap();
        std::fs::write(
            junit_dir.join("vitest.xml"),
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<testsuites tests=\"3\" failures=\"0\">\n",
                "  <testsuite name=\"other\">\n",
                "    <testcase classname=\"./sdks\\typescript\\other.test.ts\" name=\"handles ping\" time=\"0.01\"/>\n",
                "    <testcase classname=\"   \" name=\"empty class\" time=\"0.01\"/>\n",
                "    <testcase classname=\"./\" name=\"dot slash class\" time=\"0.01\"/>\n",
                "  </testsuite>\n",
                "</testsuites>\n",
            ),
        )
        .unwrap();

        let index = JunitIndex::load(dir.path(), &[junit_dir]).unwrap();
        assert_eq!(
            index.lookup("vitest", "sdks/typescript/other.test.ts > handles ping"),
            Some(Ending::Passed)
        );
        assert_eq!(index.lookup("vitest", "handles ping"), None);
        assert_eq!(
            index.lookup("vitest", "conformance/mcp/tests/a.test.ts > handles ping"),
            None
        );
        assert_eq!(index.lookup("vitest", "empty class"), None);
        assert_eq!(index.lookup("vitest", "dot slash class"), None);
        assert_eq!(index.vitest.len(), 1);

        let roots = workspace_roots(dir.path());
        assert_eq!(normalize_vitest_file("", &roots), None);
        assert_eq!(normalize_vitest_file("./", &roots), None);
        assert_eq!(
            normalize_vitest_file("./conformance\\mcp\\tests\\a.test.ts", &roots).as_deref(),
            Some("conformance/mcp/tests/a.test.ts")
        );
    }

    #[test]
    fn rust_conformance_requires_passed_test_and_flags_any_skipped_test() {
        let mut index = JunitIndex::default();
        index.nextest.insert(
            "goodfetch-conformance::it gate::skipped".to_owned(),
            Ending::Skipped,
        );
        index
            .nextest
            .insert("goodfetch-mcp revisions::ok".to_owned(), Ending::Passed);
        index.nextest.insert(
            "goodfetch-mcp revisions::skipped".to_owned(),
            Ending::Skipped,
        );
        index.nextest.insert(
            "goodfetch-collie::it client_conformance::hello".to_owned(),
            Ending::Passed,
        );
        index.nextest.insert(
            "goodfetch-foxhound::it client_conformance::crawl".to_owned(),
            Ending::Passed,
        );
        index.nextest.insert(
            "goodfetch-collie-client::it start::connects".to_owned(),
            Ending::Passed,
        );

        let mut findings = Vec::new();
        let verified = index.verify_rust_conformance(&BTreeSet::new(), &mut findings);
        let summary: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.kind, f.subject.as_str()))
            .collect();
        assert_eq!(verified, 4);
        assert!(
            summary.contains(&(
                "skipped-conformance-test",
                "goodfetch-conformance::it gate::skipped"
            )),
            "{summary:?}"
        );
        assert!(
            summary.contains(&("missing-conformance-suite", "goodfetch-conformance::it")),
            "{summary:?}"
        );
        assert!(
            summary.contains(&(
                "skipped-conformance-test",
                "goodfetch-mcp revisions::skipped"
            )),
            "{summary:?}"
        );
        assert!(
            !summary.contains(&("missing-conformance-suite", "goodfetch-mcp")),
            "{summary:?}"
        );
    }
}
