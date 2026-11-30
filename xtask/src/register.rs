//! `xtask register check`, in `just lint`: keeps `ci/quality-register.toml`
//! (and `TESTING.md`'s generated Quality register) honest (ADR 0140). It reads
//! the typed TOML manifest and ADR 0140's Shared-path inventory, and fails on
//! an unreadable manifest, a forbidden competitive ratio row, an enforced row
//! whose command does not exist, an expired Exception, a Shared path with no
//! row, a row above its contract with no Exception, and a difference from
//! `xtask perf`'s ceilings. From [`NOTICE_DAYS`] before an Exception's expiry
//! to that day, it notes the Exception, which fails nothing.

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

mod commands;
mod coverage;
pub(crate) mod manifest;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;

use anyhow::{Context as _, Result};
use clap::Subcommand;
use jiff::civil::Date;
use regex::Regex;

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::markdown;
use crate::perf;

pub(crate) use manifest::{
    FORBIDDEN_COMPETITIVE_ROWS, MANIFEST, QualityRegister, SECTION, TESTING_FILE, Tier,
};

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Fails on a register that drifts from ADR 0140 or `xtask perf`.
    Check {
        /// Today's date in UTC, `YYYY-MM-DD`; the system's when left out.
        #[arg(long)]
        today: Option<Date>,
    },
    /// Compares the coverage job's reports with the `coverage.project` row
    /// and keeps one issue on a fall (ADR 0072).
    Coverage(coverage::Arguments),
    /// Regenerates `TESTING.md`'s Quality register tables from
    /// `ci/quality-register.toml` (the Quality register subset of `xtask codegen`).
    Render,
}

/// The folder holding ADR 0140, whose file name starts with `ADR_PREFIX`.
const ADR_FOLDER: &str = "docs/adr";
const ADR_PREFIX: &str = "0140-";
/// The subject of a finding on ADR 0140's inventory.
const ADR: &str = "ADR 0140";

const UNREADABLE: &str = "register-unreadable";

/// How many days before its expiry an Exception is noted (the owner,
/// 2026-11-10, ADR 0140's note of that day).
const NOTICE_DAYS: i32 = 21;

/// What the check found: findings fail it, notes do not.
struct Checked {
    findings: Vec<Finding>,
    notes: Vec<Finding>,
}

pub(crate) fn run(
    command: &Command,
    environment: &Environment,
    xtask: &clap::Command,
) -> Result<ExitCode> {
    let today = match command {
        Command::Check { today } => today,
        Command::Coverage(arguments) => return coverage::run(arguments, environment),
        Command::Render => {
            let register = QualityRegister::read(&environment.root)?;
            let testing_path = environment.root.join(TESTING_FILE);
            let current = read(&testing_path)?;
            let rendered = manifest::render_testing(&current, &register)?;
            std::fs::write(&testing_path, rendered)
                .with_context(|| format!("writing {}", testing_path.display()))?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    let today = today.unwrap_or_else(|| {
        jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
    });
    let checked = checked(&environment.root, today, xtask)?;
    check::note(&checked.notes);
    Ok(check::report(&checked.findings))
}

fn checked(root: &Path, today: Date, xtask: &clap::Command) -> Result<Checked> {
    let mut findings = Vec::new();
    let manifest_text = read(&root.join(MANIFEST));
    let register = match manifest_text {
        Ok(text) => match QualityRegister::parse(&text) {
            Ok(register) => Some(register),
            Err(error) => {
                findings.push(Finding::new(
                    UNREADABLE,
                    MANIFEST,
                    format!("the Quality register manifest cannot be parsed: {error}"),
                ));
                None
            }
        },
        Err(error) => {
            findings.push(Finding::new(
                UNREADABLE,
                MANIFEST,
                format!("the Quality register manifest is missing or unreadable: {error}"),
            ));
            None
        }
    };
    let inventory = shared_path_ids(&read(&adr_file(root)?)?);
    if inventory.is_none() {
        findings.push(Finding::new(
            UNREADABLE,
            ADR,
            "the table of \"The Shared paths\" is missing or empty",
        ));
    }
    let Some(register) = register else {
        return Ok(Checked {
            findings,
            notes: Vec::new(),
        });
    };
    let justfile = read(&root.join("justfile"))?;
    findings.extend(no_competitive_ratios(&register));
    findings.extend(enforced_commands(&register, root, &justfile, xtask));
    let Checked {
        findings: expired,
        notes,
    } = exceptions(&register, today);
    findings.extend(expired);
    findings.extend(ceilings(&register));
    findings.extend(figures_above_contract(&register));
    if let Some(paths) = inventory {
        findings.extend(paths_covered(&register, &paths));
    }
    Ok(Checked { findings, notes })
}

/// What the check reads from the clock, read for `today`, for `xtask gate
/// plan` before it reuses a green lint on the same tree (ADR 0135): `Ok`
/// while no Exception is past its expiry, the check's one verdict that moves
/// with the day, or why not. A register that cannot be read does not hold.
pub(crate) fn exceptions_hold(root: &Path, today: Date) -> Result<(), String> {
    let register = QualityRegister::read(root).map_err(|error| format!("{error:#}"))?;
    match exceptions(&register, today).findings.first() {
        None => Ok(()),
        Some(finding) => Err(format!("{}: {}", finding.subject, finding.message)),
    }
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn adr_file(root: &Path) -> Result<PathBuf> {
    let folder = root.join(ADR_FOLDER);
    std::fs::read_dir(&folder)
        .with_context(|| format!("reading {}", folder.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(ADR_PREFIX))
        })
        .with_context(|| format!("{} holds no {ADR_PREFIX}*", folder.display()))
}

/// Reads only the Shared-path IDs (`**F1**`, `**C1**`, …) from ADR 0140's
/// `### The Shared paths` table, with no prose stemming or English parsing.
fn shared_path_ids(adr_text: &str) -> Option<Vec<String>> {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\*\*(\w+)\*\*").expect("invariant: a valid pattern"));
    let section = markdown::section(adr_text.lines(), "### The Shared paths")?;
    let table = markdown::first_table(&section)?;
    let path_col = table.column("Path")?;
    let ids: Option<Vec<String>> = table
        .rows
        .iter()
        .map(|row| {
            let cell = row.cells.get(path_col)?;
            Some(ID.captures(cell)?[1].to_owned())
        })
        .collect();
    ids.filter(|list| !list.is_empty())
}

/// Rejects any competitive Spider/Playwright ratio row inside the internal
/// Quality register (ADR 0140 amendment of 2026-11-30).
fn no_competitive_ratios(register: &QualityRegister) -> Vec<Finding> {
    register
        .rows
        .iter()
        .filter(|row| {
            FORBIDDEN_COMPETITIVE_ROWS.contains(&row.id.as_str())
                || row.id.starts_with("foxhound.spider_")
                || row.id == "collie.playwright_command_ratio"
        })
        .map(|row| {
            Finding::new(
                "competitive-ratio-in-register",
                &row.id,
                "competitive comparison ratios belong in the Layer 3 harness (ADR 0025), never in the internal Quality register (ADR 0140)",
            )
        })
        .collect()
}

fn enforced_commands(
    register: &QualityRegister,
    root: &Path,
    justfile: &str,
    xtask: &clap::Command,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for check in &register.enforced_checks {
        for command in &check.checked_by {
            if !commands::exists(command, root, justfile, xtask) {
                findings.push(Finding::new(
                    "command-missing",
                    &check.dimension,
                    format!(
                        "`{command}` is no recipe of the justfile, command of xtask, file or text a recipe runs"
                    ),
                ));
            }
        }
    }
    for row in register
        .rows
        .iter()
        .filter(|row| row.tier == Tier::Enforced)
    {
        for command in manifest::code_spans(row.checked_by_text()) {
            if !commands::exists(command, root, justfile, xtask) {
                findings.push(Finding::new(
                    "command-missing",
                    &row.id,
                    format!(
                        "`{command}` is no recipe of the justfile, command of xtask, file or text a recipe runs"
                    ),
                ));
            }
        }
    }
    findings
}

/// The Exceptions' findings, an unreadable or a passed expiry, and the notes
/// of those that expire within [`NOTICE_DAYS`].
fn exceptions(register: &QualityRegister, today: Date) -> Checked {
    let (mut findings, mut notes) = (Vec::new(), Vec::new());
    for exception in &register.exceptions {
        let expires = exception.expires.as_str();
        match expires.parse::<Date>() {
            Err(_) => findings.push(Finding::new(
                UNREADABLE,
                &exception.id,
                format!("its expiry \"{expires}\" is no date"),
            )),
            Ok(date) if date < today => findings.push(Finding::new(
                "exception-expired",
                &exception.id,
                format!("it expired on {date}: remove the gap, or ask the owner to extend it"),
            )),
            Ok(date) => {
                let days = today
                    .until(date)
                    .expect(
                        "invariant: two dates' difference in days never fails (jiff's `Date::until`)",
                    )
                    .get_days();
                if days <= NOTICE_DAYS {
                    notes.push(Finding::new(
                        "exception-expires-soon",
                        &exception.id,
                        format!(
                            "expires on {date}, in {days} {}; removed by {}",
                            if days == 1 { "day" } else { "days" },
                            exception.removed_by
                        ),
                    ));
                }
            }
        }
    }
    Checked { findings, notes }
}

/// Every Shared path in ADR 0140's inventory must have at least one row in the
/// register.
fn paths_covered(register: &QualityRegister, paths: &[String]) -> Vec<Finding> {
    paths
        .iter()
        .filter(|path_id| !register.rows.iter().any(|row| row.path == **path_id))
        .map(|path_id| {
            Finding::new(
                "path-without-row",
                path_id,
                "this path of ADR 0140 has no row in the register",
            )
        })
        .collect()
}

/// Each row whose Today figure is over its own `contract.max` with no
/// Exception naming it: a gap above the contract is an Exception (ADR 0140).
fn figures_above_contract(register: &QualityRegister) -> Vec<Finding> {
    let waived: BTreeSet<&str> = register
        .exceptions
        .iter()
        .flat_map(|ex| ex.rules.iter().map(String::as_str))
        .collect();
    register
        .rows
        .iter()
        .filter_map(|row| {
            let cap = row.contract.max?;
            let is_waived = row.exception.is_some() || waived.contains(row.id.as_str());
            if is_waived {
                return None;
            }
            let over = row
                .today
                .contract_checked_figures()
                .into_iter()
                .find(|figure| *figure > cap)?;
            Some(Finding::new(
                "row-above-contract",
                &row.id,
                format!(
                    "its figure {} is over its contract's {}, and no Exception names it",
                    manifest::format_number(over),
                    manifest::format_number(cap),
                ),
            ))
        })
        .collect()
}

/// Each of `xtask perf`'s ceilings against the row of its benchmark, both
/// ways: the register is the source of the numbers (ADR 0140).
fn ceilings(register: &QualityRegister) -> Vec<Finding> {
    const DIFFERENCE: &str = "ceiling-difference";
    let limits: Vec<(&str, u64)> = perf::ceiling_limits().collect();
    let mut findings = Vec::new();
    for (subject, max) in &limits {
        let row = register.rows.iter().find(|row| {
            row.benchmark
                .as_deref()
                .is_some_and(|span| names(subject, span))
        });
        let Some(row) = row else {
            findings.push(Finding::new(
                DIFFERENCE,
                *subject,
                format!("`xtask perf` holds this ceiling at {max}, and no row names its benchmark"),
            ));
            continue;
        };
        let row_max = row
            .contract
            .max
            .filter(|v| v.is_finite() && *v >= 0.0 && v.fract().abs() < 1e-9)
            .map(|v| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "checked non-negative integral f64"
                )]
                let int = v.round() as u64;
                int
            });
        if row_max != Some(*max) {
            findings.push(Finding::new(
                DIFFERENCE,
                *subject,
                format!(
                    "`xtask perf` holds this ceiling at {max}, and {} says {}",
                    row.id,
                    row.contract.display()
                ),
            ));
        }
    }
    for row in &register.rows {
        let Some(span) = row.benchmark.as_deref() else {
            continue;
        };
        let unheld = (span.starts_with("heap::") || span.starts_with("size-limit/"))
            && !limits.iter().any(|(subject, _)| names(subject, span));
        if unheld {
            findings.push(Finding::new(
                DIFFERENCE,
                &row.id,
                "its benchmark has no ceiling in `xtask perf`",
            ));
        }
    }
    findings
}

/// Whether `span`, a row's benchmark, names the ceiling's `subject`: whole, or
/// its benchmark, the `/`-separated part that holds a `::` path. A crate or a
/// scenario alone names no ceiling: several benchmarks share them.
fn names(subject: &str, span: &str) -> bool {
    subject == span
        || subject
            .split('/')
            .any(|part| part == span && part.contains("::"))
}
