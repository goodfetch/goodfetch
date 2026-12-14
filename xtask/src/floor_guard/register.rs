//! The Quality register (`ci/quality-register.toml`) and Floor text sections
//! (`TESTING.md`) as the floor guard reads them, and what weakens them from
//! the merge base to the head, by the register's Rules: tightening is silent,
//! loosening is loud, and a change whose direction cannot be read is loud.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use anyhow::{Context as _, Result, anyhow, ensure};
use regex::Regex;
use serde::Deserialize;

use crate::check::Finding;
use crate::markdown;
use crate::register::manifest::{ExceptionRegression, QualityRegister, SECTION};

/// The typed protected-files manifest replacing the legacy inline prose list
/// in `TESTING.md`.
pub(crate) const PROTECTED_FILES_MANIFEST: &str = "ci/protected-files.toml";

/// The sections of `TESTING.md` whose every line is a rule of the Floor's,
/// compared as text.
const TEXT_SECTIONS: [&str; 3] = ["Floor", "Recorded changes", "Rules"];
const GATE_FILES_BULLET: &str = "- **No edit to the gate's own files**";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectedFilesManifest {
    version: u32,
    paths: Vec<String>,
}

/// The gate's own protected files and folder prefixes, read from
/// `ci/protected-files.toml` (or, for pre-manifest merge bases during
/// transition, parsed fail-closed from `TESTING.md`'s legacy Floor bullet).
pub(crate) struct ProtectedFiles {
    paths: Vec<String>,
}

impl ProtectedFiles {
    /// Parses a typed `ci/protected-files.toml` manifest, failing closed on
    /// unknown fields, unsupported versions, empty lists, malformed paths, or
    /// duplicate entries.
    pub(crate) fn parse(toml_text: &str) -> Result<Self> {
        let manifest: ProtectedFilesManifest = toml::from_str(toml_text)
            .with_context(|| format!("parsing {PROTECTED_FILES_MANIFEST}"))?;
        ensure!(
            manifest.version == 1,
            "unsupported {PROTECTED_FILES_MANIFEST} version {}",
            manifest.version
        );
        ensure!(
            !manifest.paths.is_empty(),
            "{PROTECTED_FILES_MANIFEST} lists no protected files"
        );
        let mut seen = BTreeSet::new();
        for path in &manifest.paths {
            ensure!(
                !path.is_empty() && path.trim() == path,
                "{PROTECTED_FILES_MANIFEST} contains an empty or padded path `{path}`"
            );
            ensure!(
                !path.starts_with('/') && !path.split('/').any(|segment| segment == ".."),
                "{PROTECTED_FILES_MANIFEST} contains a non-repo-relative path `{path}`"
            );
            ensure!(
                seen.insert(path.as_str()),
                "{PROTECTED_FILES_MANIFEST} lists duplicate path `{path}`"
            );
        }
        Ok(Self {
            paths: manifest.paths,
        })
    }

    /// Whether the protected-files manifest names `path` as one of the gate's
    /// files (exact match, or inside a folder prefix ending in `/`).
    pub(crate) fn is_gate_file(&self, path: &str) -> bool {
        self.paths.iter().any(|file| {
            if file.ends_with('/') {
                path.starts_with(file.as_str())
            } else {
                path == file
            }
        })
    }

    /// Every listed protected file or folder prefix.
    #[cfg(test)]
    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }
}

/// The Floor text sections extracted from `TESTING.md`.
pub(crate) struct TestingSections {
    text: BTreeMap<&'static str, BTreeMap<String, usize>>,
    floor_lines: Vec<String>,
}

/// Locates the slice after the list-introducing colon preceding a backticked
/// path outside backticks so colons inside prose backticks (such as
/// `` `Quality-change: <file>: <reason>` ``) and colons in trailing prose
/// after the path list never hide the path list.
fn gate_files_list_slice(line: &str) -> Option<&str> {
    let mut in_backticks = false;
    for (idx, &byte) in line.as_bytes().iter().enumerate() {
        if byte == b'`' {
            in_backticks = !in_backticks;
        } else if !in_backticks && byte == b':' {
            let rest = &line[idx + 1..];
            if rest.trim_start_matches(' ').starts_with('`') {
                return Some(rest);
            }
        }
    }
    None
}

/// The paths the Floor's bullet on the gate's own files names, each a file or,
/// ending in `/`, a folder. Parses every backticked span after the
/// list-introducing colon preceding a backticked path outside backticks so
/// both nested paths and root-level files (without a `/`) are enforced, while
/// prose backticks before the list and colons in trailing prose after it are
/// ignored.
fn legacy_gate_files(floor: &[String]) -> Result<ProtectedFiles> {
    let line = floor
        .iter()
        .find(|line| line.starts_with(GATE_FILES_BULLET))
        .ok_or_else(|| anyhow!("Floor section is missing required bullet `{GATE_FILES_BULLET}`"))?;
    let list = gate_files_list_slice(line).ok_or_else(|| {
        anyhow!(
            "Floor bullet `{GATE_FILES_BULLET}` has no list-introducing `: ` before backticked paths"
        )
    })?;
    let mut files = Vec::new();
    let mut parts = list.split('`');
    let _ = parts.next();
    while let (Some(span), Some(_)) = (parts.next(), parts.next()) {
        let trimmed = span.trim();
        if !trimmed.is_empty() {
            files.push(trimmed.to_owned());
        }
    }
    ensure!(
        !files.is_empty(),
        "Floor bullet `{GATE_FILES_BULLET}` lists no gate files"
    );
    Ok(ProtectedFiles { paths: files })
}

/// Reads the `### Floor`, `### Recorded changes`, and `### Rules` sections of
/// `TESTING.md`; `None` when `TESTING.md` holds no `## Quality register`.
pub(crate) fn read_testing_sections(testing: &str) -> Result<Option<TestingSections>> {
    let Some(register_lines) = markdown::section(testing.lines(), SECTION) else {
        return Ok(None);
    };
    let mut text = BTreeMap::new();
    let mut floor_lines = Vec::new();
    for section in TEXT_SECTIONS {
        let lines = markdown::section(register_lines.iter().copied(), &format!("### {section}"))
            .ok_or_else(|| anyhow!("the register has no `### {section}` section"))?;
        let mut counted: BTreeMap<String, usize> = BTreeMap::new();
        for line in lines.iter().filter(|line| !line.trim().is_empty()) {
            *counted.entry((*line).to_owned()).or_default() += 1;
        }
        text.insert(section, counted);
        if section == "Floor" {
            floor_lines = lines.into_iter().map(str::to_owned).collect();
        }
    }
    Ok(Some(TestingSections { text, floor_lines }))
}

impl TestingSections {
    /// Parses the legacy inline gate-files bullet from `TESTING.md` for
    /// transition merge bases that predate `ci/protected-files.toml`. Fails
    /// closed when the bullet or its path list is missing or empty.
    pub(crate) fn legacy_gate_files(&self) -> Result<ProtectedFiles> {
        legacy_gate_files(&self.floor_lines)
    }
}

/// Parses a `ci/quality-register.toml` manifest for the floor guard.
pub(crate) fn read_manifest(toml_text: &str) -> Result<QualityRegister> {
    QualityRegister::parse(toml_text).context("parsing the Quality register manifest")
}

fn weakened(row: &str, why: &str) -> Finding {
    Finding::new(
        "row-weakened",
        row,
        format!(
            "{why}; the register's Rules ask the owner, and a `Quality-change` trailer naming it"
        ),
    )
}

/// Findings for any change to the `Floor`, `Recorded changes`, or `Rules` text
/// sections between `base` and `head`.
pub(super) fn text_section_findings(
    base: &TestingSections,
    head: &TestingSections,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for section in TEXT_SECTIONS {
        if base.text.get(section) != head.text.get(section) {
            findings.push(weakened(section, &format!("`### {section}` changed")));
        }
    }
    findings
}

/// The moves that weaken `head` against `base` in `ci/quality-register.toml`.
pub(super) fn manifest_findings(base: &QualityRegister, head: &QualityRegister) -> Vec<Finding> {
    let mut findings = Vec::new();
    enforced_checks(base, head, &mut findings);
    rows(base, head, &mut findings);
    exceptions(base, head, &mut findings);
    findings
}

/// Leading number in a policy check's `rule` string (e.g. `0 warnings`, `≤ 2`).
fn leading_number(text: &str) -> Option<f64> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[≤≥<>=~\s]*(\d+(?:\.\d+)?)")
            .expect("invariant: the guard's patterns are valid")
    });
    NUMBER.captures(text)?[1].parse().ok()
}

fn rule_loosened(base: &str, head: &str) -> bool {
    if base == head {
        return false;
    }
    match (leading_number(base), leading_number(head)) {
        (Some(was), Some(now)) if (was - now).abs() > f64::EPSILON => now > was,
        (Some(_), _) | (None, None) => true,
        (None, Some(_)) => false,
    }
}

fn enforced_checks(base: &QualityRegister, head: &QualityRegister, findings: &mut Vec<Finding>) {
    for (dimension, reason) in head.enforced_check_regressions_from(base, rule_loosened) {
        findings.push(weakened(dimension, reason));
    }
}

fn rows(base: &QualityRegister, head: &QualityRegister, findings: &mut Vec<Finding>) {
    for (id, reason) in head.row_regressions_from(base) {
        findings.push(weakened(id, reason));
    }
}

fn exceptions(base: &QualityRegister, head: &QualityRegister, findings: &mut Vec<Finding>) {
    for (id, regression) in head.exception_regressions_from(base) {
        match regression {
            ExceptionRegression::Added => {
                findings.push(Finding::new(
                    "exception-added",
                    id,
                    "a new Exception needs the owner, or a first measure's adoption, and a `Quality-change` trailer naming it",
                ));
            }
            ExceptionRegression::Weakened => {
                findings.push(Finding::new(
                    "exception-weakened",
                    id,
                    "an Exception was extended; that needs the owner, and a `Quality-change` trailer naming it",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TESTING: &str = "\
# Testing

## Quality register

### Floor

- **No edit to the gate's own files** (its benchmarks, the harnesses `xtask counts` runs, and `Quality-change: <file>: <reason>`) without a `Quality-change` trailer. The guard reads them from this line, at the merge base: `ci/t3-run.sh`, `xtask/src/gate/`, `.config/nextest.toml`, `playwright.config.ts`, `vitest.config.ts`.

### Recorded changes

- **A change the Floor would flag carries a commit trailer.**

### Rules

- **Tightening is silent; loosening is loud.**
";

    #[rstest::rstest]
    #[case::nested_script("ci/t3-run.sh", true)]
    #[case::nested_directory_member("xtask/src/gate/dag.rs", true)]
    #[case::dotfile_nested_config(".config/nextest.toml", true)]
    #[case::root_playwright_config("playwright.config.ts", true)]
    #[case::root_vitest_config("vitest.config.ts", true)]
    #[case::prose_command_before_colon("xtask counts", false)]
    #[case::prose_trailer_name_before_colon("Quality-change", false)]
    #[case::prose_trailer_syntax_before_colon("Quality-change: <file>: <reason>", false)]
    #[case::unlisted_root_file("README.md", false)]
    fn gate_files_extracts_nested_and_root_paths_after_colon_and_ignores_prose(
        #[case] path: &str,
        #[case] expected: bool,
    ) {
        let sections = read_testing_sections(SAMPLE_TESTING)
            .unwrap()
            .expect("sample has Quality register");
        let protected = sections.legacy_gate_files().unwrap();
        assert_eq!(protected.is_gate_file(path), expected, "path={path}");
    }

    #[test]
    fn gate_files_ignores_colons_in_trailing_prose_after_backticked_list() {
        let testing = "\
# Testing

## Quality register

### Floor

- **No edit to the gate's own files** (using `Quality-change: <file>: <reason>`) without a `Quality-change` trailer. The guard reads them from this line, at the merge base: `ci/t3-run.sh`, `xtask/src/gate/`, `playwright.config.ts`. Note: see ADR 0140 for details.

### Recorded changes

- **A change the Floor would flag carries a commit trailer.**

### Rules

- **Tightening is silent; loosening is loud.**
";
        let sections = read_testing_sections(testing)
            .unwrap()
            .expect("sample has Quality register");
        let protected = sections.legacy_gate_files().unwrap();
        assert!(protected.is_gate_file("ci/t3-run.sh"));
        assert!(protected.is_gate_file("xtask/src/gate/dag.rs"));
        assert!(protected.is_gate_file("playwright.config.ts"));
        assert!(!protected.is_gate_file("Quality-change: <file>: <reason>"));
    }

    #[test]
    fn legacy_gate_files_fails_closed_when_floor_bullet_is_missing() {
        let testing = "\
# Testing

## Quality register

### Floor

- **No new suppression comment.**

### Recorded changes

- **A change the Floor would flag carries a commit trailer.**

### Rules

- **Tightening is silent; loosening is loud.**
";
        let sections = read_testing_sections(testing)
            .unwrap()
            .expect("sample has Quality register");
        let err = sections
            .legacy_gate_files()
            .err()
            .expect("missing gate-files bullet must fail closed");
        assert!(
            err.to_string().contains("missing required bullet"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn protected_files_manifest_fails_closed_on_empty_duplicate_or_bad_version() {
        assert!(ProtectedFiles::parse("version = 1\npaths = []\n").is_err());
        assert!(ProtectedFiles::parse("version = 2\npaths = [\"ci/lint.sh\"]\n").is_err());
        assert!(
            ProtectedFiles::parse("version = 1\npaths = [\"ci/lint.sh\", \"ci/lint.sh\"]\n")
                .is_err()
        );
        assert!(ProtectedFiles::parse("version = 1\npaths = [\"/etc/passwd\"]\n").is_err());
        let ok =
            ProtectedFiles::parse("version = 1\npaths = [\"ci/lint.sh\", \"xtask/src/gate/\"]\n")
                .unwrap();
        assert!(ok.is_gate_file("ci/lint.sh"));
        assert!(ok.is_gate_file("xtask/src/gate/dag.rs"));
        assert!(!ok.is_gate_file("xtask/src/git.rs"));
        assert_eq!(ok.paths(), &["ci/lint.sh", "xtask/src/gate/"]);
    }
}
