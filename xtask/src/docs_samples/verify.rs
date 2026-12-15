//! Manifest and runner-count verification for `xtask docs-samples check`
//! (ADR 0068, ADR 0097): compares the extracted `manifest.json` against the
//! docs build's `language-check` list (or direct source counts) and runner
//! case-count reports.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use serde::Deserialize;

use super::{Check, Manifest, OUTPUT, Piece, Runner, blocks, pieces, render, sources};
use crate::check::{self, Finding};
use crate::output;

/// One entry of the docs build's `language-check` list (docs pages and
/// published package READMEs; ADR 0097, issue 150).
#[derive(Deserialize)]
struct LanguageCheckEntry {
    page: String,
    rendering: String,
    language: String,
}

#[derive(Deserialize)]
struct LanguageCheckList {
    samples: Vec<LanguageCheckEntry>,
}

/// One runner's reported case count for a Product (ADR 0068).
#[derive(Deserialize)]
struct RunnerCountEntry {
    runner: String,
    product: String,
    count: usize,
    #[serde(default)]
    check: Option<Check>,
    #[serde(default)]
    run_id: Option<String>,
}

pub(super) struct RunnerCountOptions<'a> {
    pub(super) paths: &'a [PathBuf],
    pub(super) dir: Option<&'a Path>,
    pub(super) require_counts: bool,
    pub(super) expected_run_id: Option<&'a str>,
    pub(super) expected_products: &'a [String],
    pub(super) expected_runners: &'a [Runner],
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RunnerCountsFile {
    Many { counts: Vec<RunnerCountEntry> },
    One(RunnerCountEntry),
}

impl RunnerCountsFile {
    fn into_entries(self) -> Vec<RunnerCountEntry> {
        match self {
            Self::Many { counts } => counts,
            Self::One(entry) => vec![entry],
        }
    }
}

/// Counts sample entries directly from `sources` (docs pages and published
/// package READMEs) when no `language-check.json` is supplied.
fn count_from_sources(root: &Path) -> Result<Result<Vec<LanguageCheckEntry>, Vec<Finding>>> {
    let mut counted = Vec::new();
    for source in sources(root)? {
        let text = std::fs::read_to_string(root.join(&source.path))
            .with_context(|| format!("reading {}", source.path))?;
        let renderings = match source.readme_of {
            Some(product) => vec![render::readme(product, &text)],
            None => match render::page(&source.path, &text) {
                Ok(renderings) => renderings,
                Err(findings) => return Ok(Err(findings)),
            },
        };
        for rendering in &renderings {
            let blocks = blocks::fenced(&rendering.lines);
            for piece in pieces(&blocks) {
                let Ok(piece) = piece else { continue };
                let block = match piece {
                    Piece::One(block, _) | Piece::Pair(block, _) => block,
                };
                counted.push(LanguageCheckEntry {
                    page: source.path.clone(),
                    rendering: rendering.product.key().to_owned(),
                    language: block.language.clone(),
                });
            }
        }
    }
    Ok(Ok(counted))
}

fn collect_runner_count_paths(options: &RunnerCountOptions<'_>) -> Result<Vec<PathBuf>> {
    let mut paths = options.paths.to_vec();
    if let Some(dir) = options.dir
        && dir.is_dir()
    {
        let mut from_dir = Vec::new();
        for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                from_dir.push(path);
            }
        }
        from_dir.sort();
        paths.extend(from_dir);
    }
    Ok(paths)
}

/// Whether `runner` checks and reports `Check::Static` samples alongside
/// `Check::Run` samples (`rustdoc` compiles `no_run` blocks, `pytest` lints
/// Python static blocks, and `vitest` statically checks TypeScript static
/// blocks; BUG-09 / BG-15).
pub(super) fn runner_checks_static(runner: &str) -> bool {
    matches!(runner, "rustdoc" | "pytest" | "vitest")
}

fn expected_counts_by_runner(
    manifest: &Manifest,
    expected_products: &[String],
    expected_runners: &[Runner],
) -> BTreeMap<(String, String), usize> {
    let expected_filter: Option<BTreeSet<&str>> = if expected_products.is_empty() {
        None
    } else {
        Some(
            expected_products
                .iter()
                .map(String::as_str)
                .filter(|product| *product != "none")
                .collect(),
        )
    };
    let expected_runner_filter: Option<BTreeSet<&str>> = if expected_runners.is_empty() {
        None
    } else {
        Some(
            expected_runners
                .iter()
                .copied()
                .map(Runner::as_str)
                .collect(),
        )
    };
    let mut expected_by_runner: BTreeMap<(String, String), usize> = BTreeMap::new();
    for sample in &manifest.samples {
        if let Some(ref allowed) = expected_filter
            && !allowed.contains(sample.product.as_str())
        {
            continue;
        }
        if let Some(ref allowed_runners) = expected_runner_filter
            && !allowed_runners.contains(sample.runner.as_str())
        {
            continue;
        }
        let counts_for_runner = if runner_checks_static(sample.runner.as_str()) {
            matches!(sample.check, Check::Run | Check::Static)
        } else {
            sample.check == Check::Run
        };
        if counts_for_runner {
            *expected_by_runner
                .entry((sample.runner.clone(), sample.product.clone()))
                .or_default() += 1;
        }
    }
    expected_by_runner
}

/// Checks each runner count report against `manifest`, returning the number of
/// runner entries checked. When `options.require_counts` is set or any runner
/// count file is supplied, every `(runner, product)` with non-zero expected
/// samples in `manifest` must appear in the supplied reports, and every entry
/// must match `options.expected_run_id` when set.
fn check_runner_counts(
    manifest: &Manifest,
    options: &RunnerCountOptions<'_>,
    findings: &mut Vec<Finding>,
) -> Result<usize> {
    let runner_counts_paths = collect_runner_count_paths(options)?;
    if runner_counts_paths.is_empty() {
        if options.require_counts {
            findings.push(Finding::new(
                "docs-samples-runner-count",
                "runner-counts",
                "no runner count files were supplied or found in the counts directory",
            ));
        }
        return Ok(0);
    }
    let expected_by_runner = expected_counts_by_runner(
        manifest,
        options.expected_products,
        options.expected_runners,
    );

    let mut runner_checks = 0usize;
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for path in &runner_counts_paths {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let parsed: RunnerCountsFile =
            serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
        for entry in parsed.into_entries() {
            runner_checks += 1;
            seen.insert((entry.runner.clone(), entry.product.clone()));
            if let Some(expected_id) = options.expected_run_id
                && entry.run_id.as_deref() != Some(expected_id)
            {
                let got = entry.run_id.as_deref().unwrap_or("<missing>");
                findings.push(Finding::new(
                    "docs-samples-runner-run-id",
                    format!("{}:{}", entry.runner, entry.product),
                    format!(
                        "{} ({}) reported run_id {got}, expected {expected_id}",
                        entry.runner, entry.product
                    ),
                ));
            }
            let expected_count = manifest
                .samples
                .iter()
                .filter(|sample| {
                    sample.runner == entry.runner
                        && sample.product == entry.product
                        && match entry.check {
                            Some(kind) => sample.check == kind,
                            None if runner_checks_static(entry.runner.as_str()) => {
                                matches!(sample.check, Check::Run | Check::Static)
                            }
                            None => sample.check == Check::Run,
                        }
                })
                .count();
            if entry.count != expected_count {
                findings.push(Finding::new(
                    "docs-samples-runner-count",
                    format!("{}:{}", entry.runner, entry.product),
                    format!(
                        "{} ({}) reported {} case(s) but manifest.json expects {expected_count}",
                        entry.runner, entry.product, entry.count
                    ),
                ));
            }
        }
    }
    for ((runner, product), expected_count) in expected_by_runner {
        if !seen.contains(&(runner.clone(), product.clone())) {
            findings.push(Finding::new(
                "docs-samples-runner-count",
                format!("{runner}:{product}"),
                format!(
                    "{runner} ({product}) reported no count, but manifest.json expects {expected_count}"
                ),
            ));
        }
    }
    Ok(runner_checks)
}

/// Compares `manifest` against `language_check` (or counts directly from the
/// workspace's `docs/` and published package READMEs when `language_check` is
/// omitted) and any `runner_counts` files, failing on any mismatch.
pub(super) fn check_manifest(
    root: &Path,
    manifest_path: Option<&Path>,
    language_check_path: Option<&Path>,
    runner_options: &RunnerCountOptions<'_>,
) -> Result<ExitCode> {
    let manifest_file = manifest_path.map_or_else(
        || root.join(OUTPUT).join("manifest.json"),
        Path::to_path_buf,
    );
    let manifest_raw = std::fs::read_to_string(&manifest_file)
        .with_context(|| format!("reading {}", manifest_file.display()))?;
    let manifest: Manifest = serde_json::from_str(&manifest_raw)
        .with_context(|| format!("parsing {}", manifest_file.display()))?;

    let expected_entries: Vec<LanguageCheckEntry> = if let Some(path) = language_check_path {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let parsed: LanguageCheckList =
            serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
        parsed.samples
    } else {
        match count_from_sources(root)? {
            Ok(counted) => counted,
            Err(findings) => return Ok(check::report(&findings)),
        }
    };

    let mut expected: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for entry in expected_entries {
        *expected
            .entry((entry.page, entry.rendering, entry.language))
            .or_default() += 1;
    }
    let mut actual: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for sample in &manifest.samples {
        *actual
            .entry((
                sample.page.clone(),
                sample.rendering.clone(),
                sample.language.clone(),
            ))
            .or_default() += 1;
    }

    let mut findings = Vec::new();
    for (key, count) in &expected {
        let got = actual.get(key).copied().unwrap_or(0);
        if got != *count {
            findings.push(Finding::new(
                "docs-samples-count",
                format!("{}:{}", key.0, key.1),
                format!(
                    "{} rendering ({}) appears {count} time(s) in language-check but {got} time(s) in manifest.json",
                    key.1, key.2
                ),
            ));
        }
    }
    for (key, count) in &actual {
        if !expected.contains_key(key) {
            findings.push(Finding::new(
                "docs-samples-count",
                format!("{}:{}", key.0, key.1),
                format!(
                    "{} rendering ({}) appears {count} time(s) in manifest.json but is absent from language-check",
                    key.1, key.2
                ),
            ));
        }
    }

    let runner_checks = check_runner_counts(&manifest, runner_options, &mut findings)?;

    if !findings.is_empty() {
        return Ok(check::report(&findings));
    }
    output::line(&format!(
        "docs-samples check: {} sample entries match language-check ({runner_checks} runner count(s) checked)",
        actual.values().sum::<usize>()
    ));
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_samples::Sample;

    fn sample(runner: &str, product: &str) -> Sample {
        Sample {
            page: "docs/collie/install.md".to_owned(),
            rendering: "docs/collie/install.md".to_owned(),
            line: 1,
            language: "bash".to_owned(),
            markers: Vec::new(),
            runner: runner.to_owned(),
            product: product.to_owned(),
            check: Check::Run,
            file: None,
            origin: Vec::new(),
        }
    }

    #[test]
    fn check_runner_counts_honors_expected_product_filter() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest {
            samples: vec![sample("trycmd", "collie"), sample("trycmd", "foxhound")],
        };
        std::fs::write(
            dir.path().join("trycmd-collie.json"),
            r#"{"runner":"trycmd","product":"collie","count":1,"run_id":"run-1"}"#,
        )
        .unwrap();

        // Scoped to collie only: passes without foxhound report.
        let expected_collie = vec!["collie".to_owned()];
        let mut findings = Vec::new();
        let checked = check_runner_counts(
            &manifest,
            &RunnerCountOptions {
                paths: &[],
                dir: Some(dir.path()),
                require_counts: true,
                expected_run_id: Some("run-1"),
                expected_products: &expected_collie,
                expected_runners: &[],
            },
            &mut findings,
        )
        .unwrap();
        assert_eq!(checked, 1);
        assert!(
            findings.is_empty(),
            "expected no findings, got {}",
            findings.len()
        );

        // Scoped to collie with wrong run_id: still fails closed.
        let mut stale_findings = Vec::new();
        check_runner_counts(
            &manifest,
            &RunnerCountOptions {
                paths: &[],
                dir: Some(dir.path()),
                require_counts: true,
                expected_run_id: Some("run-2"),
                expected_products: &expected_collie,
                expected_runners: &[],
            },
            &mut stale_findings,
        )
        .unwrap();
        assert!(
            stale_findings
                .iter()
                .any(|f| f.kind == "docs-samples-runner-run-id"),
            "expected run_id mismatch finding, got {} findings",
            stale_findings.len()
        );
    }

    #[test]
    fn check_runner_counts_honors_expected_runner_filter() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest {
            samples: vec![
                sample("rustdoc", "collie"),
                sample("vitest", "collie"),
                sample("pytest", "collie"),
            ],
        };
        std::fs::write(
            dir.path().join("vitest-collie.json"),
            r#"{"runner":"vitest","product":"collie","count":1}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pytest-collie.json"),
            r#"{"runner":"pytest","product":"collie","count":1}"#,
        )
        .unwrap();

        // Scoped to non-Rust runners: passes without rustdoc report.
        let non_rust = vec![Runner::Vitest, Runner::Pytest];
        let mut findings = Vec::new();
        let checked = check_runner_counts(
            &manifest,
            &RunnerCountOptions {
                paths: &[],
                dir: Some(dir.path()),
                require_counts: true,
                expected_run_id: None,
                expected_products: &[],
                expected_runners: &non_rust,
            },
            &mut findings,
        )
        .unwrap();
        assert_eq!(checked, 2);
        assert!(
            findings.is_empty(),
            "expected no findings when scoped to vitest+pytest, got {}",
            findings.len()
        );

        // Unscoped (full run): still demands rustdoc report.
        let mut unscoped_findings = Vec::new();
        check_runner_counts(
            &manifest,
            &RunnerCountOptions {
                paths: &[],
                dir: Some(dir.path()),
                require_counts: true,
                expected_run_id: None,
                expected_products: &[],
                expected_runners: &[],
            },
            &mut unscoped_findings,
        )
        .unwrap();
        assert!(
            unscoped_findings
                .iter()
                .any(|f| f.kind == "docs-samples-runner-count" && f.subject == "rustdoc:collie"),
            "unscoped run must still demand rustdoc:collie, got {} findings",
            unscoped_findings.len()
        );
    }

    #[test]
    fn check_runner_counts_includes_static_samples_for_pytest_and_vitest() {
        let dir = tempfile::tempdir().unwrap();
        let mut vitest_static = sample("vitest", "collie");
        vitest_static.check = Check::Static;
        let mut pytest_static = sample("pytest", "collie");
        pytest_static.check = Check::Static;
        let manifest = Manifest {
            samples: vec![
                sample("vitest", "collie"),
                vitest_static,
                sample("pytest", "collie"),
                pytest_static,
            ],
        };
        std::fs::write(
            dir.path().join("counts.json"),
            r#"{"counts":[{"runner":"vitest","product":"collie","count":2},{"runner":"pytest","product":"collie","count":2}]}"#,
        )
        .unwrap();

        let mut findings = Vec::new();
        let checked = check_runner_counts(
            &manifest,
            &RunnerCountOptions {
                paths: &[],
                dir: Some(dir.path()),
                require_counts: true,
                expected_run_id: None,
                expected_products: &[],
                expected_runners: &[],
            },
            &mut findings,
        )
        .unwrap();
        assert_eq!(checked, 2);
        assert!(
            findings.is_empty(),
            "expected vitest and pytest static samples to count, got {} findings",
            findings.len()
        );

        // Under-reporting vitest count (dropping the static sample) must fail.
        std::fs::write(
            dir.path().join("counts.json"),
            r#"{"counts":[{"runner":"vitest","product":"collie","count":1},{"runner":"pytest","product":"collie","count":2}]}"#,
        )
        .unwrap();
        let mut mismatch = Vec::new();
        check_runner_counts(
            &manifest,
            &RunnerCountOptions {
                paths: &[],
                dir: Some(dir.path()),
                require_counts: true,
                expected_run_id: None,
                expected_products: &[],
                expected_runners: &[],
            },
            &mut mismatch,
        )
        .unwrap();
        assert!(
            mismatch
                .iter()
                .any(|f| f.kind == "docs-samples-runner-count" && f.subject == "vitest:collie"),
            "missing vitest static sample must fail runner-count check"
        );
    }
}
