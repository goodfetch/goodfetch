//! The Quality register (`ci/quality-register.toml`) and Floor text sections
//! (`TESTING.md`) as the floor guard reads them, and what weakens them from
//! the merge base to the head, by the register's Rules: tightening is silent,
//! loosening is loud, and a change whose direction cannot be read is loud.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use anyhow::{Context as _, Result, anyhow};
use regex::Regex;

use crate::check::Finding;
use crate::markdown;
use crate::register::manifest::{
    Contract, Direction, EnforcedCheck, Exception, QualityRegister, Row, SECTION, Tier, Today,
};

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
/// ending in `/`, a folder.
fn gate_files(floor: &[&str]) -> Vec<String> {
    floor
        .iter()
        .find(|line| line.starts_with(GATE_FILES_BULLET))
        .map(|line| {
            line.split('`')
                .skip(1)
                .step_by(2)
                .filter(|span| span.contains('/'))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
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
    let head_by_dim: BTreeMap<&str, &EnforcedCheck> = head
        .enforced_checks
        .iter()
        .map(|check| (check.dimension.as_str(), check))
        .collect();
    for was in &base.enforced_checks {
        let Some(now) = head_by_dim.get(was.dimension.as_str()) else {
            findings.push(weakened(
                &was.dimension,
                "an enforced row was removed or demoted",
            ));
            continue;
        };
        if rule_loosened(&was.rule, &now.rule) {
            findings.push(weakened(&was.dimension, "its Rule got looser"));
        }
        if was.checked_by != now.checked_by || was.checked_by_display != now.checked_by_display {
            findings.push(weakened(&was.dimension, "its Checked by changed"));
        }
        if was.runs_at != now.runs_at {
            findings.push(weakened(&was.dimension, "its Runs at changed"));
        }
    }
}

fn rows(base: &QualityRegister, head: &QualityRegister, findings: &mut Vec<Finding>) {
    let head_by_id: BTreeMap<&str, &Row> =
        head.rows.iter().map(|row| (row.id.as_str(), row)).collect();
    for was in &base.rows {
        let Some(now) = head_by_id.get(was.id.as_str()) else {
            let reason = match was.tier {
                Tier::Enforced => "an enforced row was removed or demoted",
                Tier::Telemetry => "a measured row was removed",
            };
            findings.push(weakened(&was.id, reason));
            continue;
        };
        if was.tier == Tier::Enforced && now.tier != Tier::Enforced {
            findings.push(weakened(&was.id, "an enforced row was removed or demoted"));
        }
        if was.direction != now.direction {
            findings.push(weakened(&was.id, "its Direction changed"));
        }
        if contract_loosened(&was.contract, &now.contract, was.direction) {
            findings.push(weakened(&was.id, "its Contract got looser"));
        }
        if today_worsened(&was.today, &now.today, was.direction) {
            findings.push(weakened(&was.id, "its Today figure got worse"));
        }
        if now.tolerance > was.tolerance + f64::EPSILON {
            findings.push(weakened(&was.id, "its tolerance got looser"));
        }
        if was.tier == Tier::Enforced && was.runs_at != now.runs_at {
            findings.push(weakened(&was.id, "its Runs at changed"));
        }
        if was.tier == Tier::Enforced && was.checked_by_text() != now.checked_by_text() {
            findings.push(weakened(&was.id, "its Checked by changed"));
        }
    }
}

fn contract_loosened(was: &Contract, now: &Contract, direction: Direction) -> bool {
    if was == now {
        return false;
    }
    match (was.max, now.max) {
        (Some(was_max), Some(now_max)) if (was_max - now_max).abs() > f64::EPSILON => {
            match direction {
                Direction::MustNotGrow => now_max > was_max,
                Direction::MustNotFall => now_max < was_max,
            }
        }
        (Some(_), None) => true,
        (Some(_), Some(_)) | (None, None) => was.text != now.text,
        (None, Some(_)) => false,
    }
}

fn figure_worsened(was: f64, now: f64, direction: Direction) -> bool {
    if (was - now).abs() <= f64::EPSILON {
        return false;
    }
    match direction {
        Direction::MustNotGrow => now > was,
        Direction::MustNotFall => now < was,
    }
}

fn map_worsened(
    was: &BTreeMap<String, f64>,
    now: &BTreeMap<String, f64>,
    direction: Direction,
) -> bool {
    for (key, was_val) in was {
        match now.get(key) {
            None => return true,
            Some(now_val) if figure_worsened(*was_val, *now_val, direction) => return true,
            Some(_) => {}
        }
    }
    false
}

fn today_worsened(was: &Today, now: &Today, direction: Direction) -> bool {
    if was == now {
        return false;
    }
    // Going from unmeasured (`not_run_yet` / no numeric figures) to measured is
    // tightening (adoption), never a loosening.
    if !was.has_figure() {
        return false;
    }
    // Losing all numeric figures is a loosening.
    if !now.has_figure() {
        return true;
    }
    if let Some(was_val) = was.value {
        match now.value {
            None => return true,
            Some(now_val) if figure_worsened(was_val, now_val, direction) => return true,
            Some(_) => {}
        }
    }
    if map_worsened(&was.by_family, &now.by_family, direction)
        || map_worsened(&was.by_cell, &now.by_cell, direction)
        || map_worsened(&was.by_kind, &now.by_kind, direction)
    {
        return true;
    }
    false
}

fn exceptions(base: &QualityRegister, head: &QualityRegister, findings: &mut Vec<Finding>) {
    let base_by_id: BTreeMap<&str, &Exception> = base
        .exceptions
        .iter()
        .map(|ex| (ex.id.as_str(), ex))
        .collect();
    for now in &head.exceptions {
        let Some(was) = base_by_id.get(now.id.as_str()) else {
            findings.push(Finding::new(
                "exception-added",
                now.id.as_str(),
                "a new Exception needs the owner, or a first measure's adoption, and a `Quality-change` trailer naming it",
            ));
            continue;
        };
        // ISO dates order lexicographically.
        let extended = now.expires > was.expires;
        let was_rules: BTreeSet<&str> = was.rules.iter().map(String::as_str).collect();
        let now_rules: BTreeSet<&str> = now.rules.iter().map(String::as_str).collect();
        let widened = !now_rules.is_subset(&was_rules);
        if extended || widened {
            findings.push(Finding::new(
                "exception-weakened",
                now.id.as_str(),
                "an Exception was extended; that needs the owner, and a `Quality-change` trailer naming it",
            ));
        }
    }
}
