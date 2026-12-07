//! The Quality register (`ci/quality-register.toml`) and Floor text sections
//! (`TESTING.md`) as the floor guard reads them, and what weakens them from
//! the merge base to the head, by the register's Rules: tightening is silent,
//! loosening is loud, and a change whose direction cannot be read is loud.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use anyhow::{Context as _, Result, anyhow};
use regex::Regex;

use crate::check::Finding;
use crate::markdown;
use crate::register::manifest::{ExceptionRegression, QualityRegister, SECTION};

/// The sections of `TESTING.md` whose every line is a rule of the Floor's,
/// compared as text.
const TEXT_SECTIONS: [&str; 3] = ["Floor", "Recorded changes", "Rules"];
const GATE_FILES_BULLET: &str = "- **No edit to the gate's own files**";

/// The Floor text sections and gate-file list extracted from `TESTING.md`.
pub(crate) struct TestingSections {
    text: BTreeMap<&'static str, BTreeMap<String, usize>>,
    gate_files: Vec<String>,
}

/// The paths the Floor's bullet on the gate's own files names, each a file or,
/// ending in `/`, a folder. Parses every backticked span after the
/// list-introducing colon so both nested paths and root-level files (without a
/// `/`) are enforced, while prose backticks before the colon are ignored.
fn gate_files(floor: &[&str]) -> Vec<String> {
    let Some(list) = floor
        .iter()
        .find(|line| line.starts_with(GATE_FILES_BULLET))
        .and_then(|line| line.rsplit_once(':'))
        .map(|(_, list)| list)
    else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut parts = list.split('`');
    let _ = parts.next();
    while let (Some(span), Some(_)) = (parts.next(), parts.next()) {
        let trimmed = span.trim();
        if !trimmed.is_empty() {
            files.push(trimmed.to_owned());
        }
    }
    files
}

/// Reads the `### Floor`, `### Recorded changes`, and `### Rules` sections of
/// `TESTING.md`; `None` when `TESTING.md` holds no `## Quality register`.
pub(crate) fn read_testing_sections(testing: &str) -> Result<Option<TestingSections>> {
    let Some(register_lines) = markdown::section(testing.lines(), SECTION) else {
        return Ok(None);
    };
    let mut text = BTreeMap::new();
    let mut files = Vec::new();
    for section in TEXT_SECTIONS {
        let lines = markdown::section(register_lines.iter().copied(), &format!("### {section}"))
            .ok_or_else(|| anyhow!("the register has no `### {section}` section"))?;
        let mut counted: BTreeMap<String, usize> = BTreeMap::new();
        for line in lines.iter().filter(|line| !line.trim().is_empty()) {
            *counted.entry((*line).to_owned()).or_default() += 1;
        }
        text.insert(section, counted);
        if section == "Floor" {
            files = gate_files(&lines);
        }
    }
    Ok(Some(TestingSections {
        text,
        gate_files: files,
    }))
}

impl TestingSections {
    /// Whether the Floor's bullet names this path as one of the gate's files.
    pub(crate) fn is_gate_file(&self, path: &str) -> bool {
        self.gate_files.iter().any(|file| {
            if file.ends_with('/') {
                path.starts_with(file.as_str())
            } else {
                path == file
            }
        })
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
        assert_eq!(sections.is_gate_file(path), expected, "path={path}");
    }
}
