//! `xtask register coverage`, the last step of ADR 0072's coverage job: adds
//! up the job's lcov reports and compares the project's line coverage with the
//! `coverage.project` row of `ci/quality-register.toml`. A fall past the
//! tolerance opens or updates one `needs-triage` issue, as `xtask budgets`
//! does, and so does a row with no figure yet, naming its first one. No figure
//! fails it or any merge: only a report or a row it cannot read does.
//!
//! `--write` puts the figure in the row of the checkout it runs in, for the
//! pull request that records it (TESTING.md: only that writes a Today value);
//! it never lowers the row.

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use jiff::Timestamp;

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::issues::{Issues, Label};
use crate::{github, output};

use super::manifest::{self, MANIFEST, QualityRegister};

#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// The folder of the job's reports, `target/coverage` as `just coverage`
    /// writes it.
    #[arg(long)]
    reports: PathBuf,
    /// Writes the figure in the row when the row has none or a lower one.
    #[arg(long)]
    write: bool,
    /// Compares against `coverage.project` and prints an informational note on
    /// regressions without calling GitHub's issues API (used by local `just
    /// coverage all` and `just coverage compare`).
    #[arg(long)]
    compare_only: bool,
    /// The repository whose issues the job keeps, and GitHub's API.
    #[command(flatten)]
    github: github::Arguments,
}

/// The row holding the figure.
const ROW: &str = "coverage.project";

/// How far the figure may fall, as a share of the row's: the register's
/// tolerance for a figure that varies (TESTING.md, Quality register, Rules).
const TOLERANCE: f64 = 0.005;

/// Each language's report, from the reports' folder (`ci/coverage.sh`).
const REPORTS: [(&str, &str); 3] = [
    ("Rust", "rust/lcov.info"),
    ("TypeScript", "vitest/lcov.info"),
    ("Python", "python/lcov.info"),
];

/// The lines of a report, and those a test ran.
#[derive(Clone, Copy, Default)]
struct Lines {
    hit: u32,
    found: u32,
}

impl Lines {
    /// The two counts added up; `None` past what a `u32` holds.
    fn plus(self, other: Self) -> Option<Self> {
        Some(Self {
            hit: self.hit.checked_add(other.hit)?,
            found: self.found.checked_add(other.found)?,
        })
    }

    /// The share of lines a test ran, in per cent.
    fn percent(self) -> f64 {
        f64::from(self.hit) / f64::from(self.found) * 100.0
    }
}

/// One language's lines.
struct Report {
    language: &'static str,
    lines: Lines,
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let manifest_path = environment.root.join(MANIFEST);
    let text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let register = QualityRegister::parse(&text)
        .with_context(|| format!("parsing {}", manifest_path.display()))?;
    let row = register.row(ROW).cloned();
    let (reports, mut findings) = read_reports(&environment.path(&arguments.reports))?;
    if row.is_none() {
        findings.push(Finding::new(
            "coverage-row-missing",
            ROW,
            format!("{MANIFEST} has no such row"),
        ));
    }
    let Some(row) = row.filter(|_| findings.is_empty()) else {
        return Ok(check::report(&findings));
    };
    let total = reports
        .iter()
        .try_fold(Lines::default(), |total, report| total.plus(report.lines))
        .context("adding up the reports' lines")?;
    let figure = total.percent();
    let (recorded, today_display) = row.today_summary();
    output::line(&format!(
        "{ROW}: {figure:.2} % of {} lines, the row holds {today_display}",
        total.found
    ));
    if arguments.write && recorded.is_none_or(|recorded| figure > recorded) {
        let written = manifest::update_row_today_value(&text, ROW, figure, Some("%"))
            .with_context(|| format!("writing {ROW} in {}", manifest_path.display()))?;
        std::fs::write(&manifest_path, written)
            .with_context(|| format!("writing {}", manifest_path.display()))?;
        output::line(&format!("wrote {figure:.2} % in {ROW}"));
        return Ok(ExitCode::SUCCESS);
    }
    if arguments.compare_only {
        match recorded {
            None => check::note(&[Finding::new(
                "coverage-first-figure",
                ROW,
                format!(
                    "measured {figure:.2} % of {} lines; run with `--write` to record the initial figure",
                    total.found
                ),
            )]),
            Some(recorded) if figure < recorded * (1.0 - TOLERANCE) => {
                check::note(&[Finding::new(
                    "coverage-fell",
                    ROW,
                    format!(
                        "measured {figure:.2} %, below {recorded:.2} % past the {:.1} % tolerance",
                        TOLERANCE * 100.0
                    ),
                )]);
            }
            Some(_) => {}
        }
        return Ok(ExitCode::SUCCESS);
    }
    let (key, title, body) = match recorded {
        None => (
            format!("{ROW} first figure"),
            format!("Coverage: write `{ROW}`'s first figure"),
            first_body(figure, &reports),
        ),
        Some(recorded) if figure < recorded * (1.0 - TOLERANCE) => (
            ROW.to_owned(),
            format!("Coverage: `{ROW}` fell"),
            fall_body(figure, recorded, &reports),
        ),
        Some(_) => return Ok(ExitCode::SUCCESS),
    };
    let api = arguments.github.api(environment.token());
    let mut issues = Issues::new(&api, &arguments.github.repository);
    // The project's coverage belongs to no spec: its issue goes to triage.
    issues.keep(
        Label::NeedsTriage,
        &key,
        &title,
        &body,
        Timestamp::now(),
        || Ok(None),
    )?;
    for action in issues.actions() {
        output::line(action);
    }
    Ok(ExitCode::SUCCESS)
}

/// Each language's report, and a finding for each one missing or unreadable:
/// a figure without a language would read as a fall, or as a rise.
fn read_reports(folder: &Path) -> Result<(Vec<Report>, Vec<Finding>)> {
    let mut reports = Vec::new();
    let mut findings = Vec::new();
    for (language, file) in REPORTS {
        let path = folder.join(file);
        match std::fs::read_to_string(&path) {
            Ok(text) => match lines(&text).filter(|lines| lines.found > 0) {
                Some(lines) => reports.push(Report { language, lines }),
                None => findings.push(Finding::new(
                    "coverage-report-unreadable",
                    language,
                    format!("{} holds no line counts it can read", path.display()),
                )),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => findings.push(Finding::new(
                "coverage-report-missing",
                language,
                format!("no {}", path.display()),
            )),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        }
    }
    Ok((reports, findings))
}

/// The `LF` and `LH` records of an lcov report added up; `None` when one is
/// no number.
fn lines(report: &str) -> Option<Lines> {
    report
        .lines()
        .try_fold(Lines::default(), |lines, line| match line.split_once(':') {
            Some(("LF", count)) => lines.plus(Lines {
                hit: 0,
                found: count.parse().ok()?,
            }),
            Some(("LH", count)) => lines.plus(Lines {
                hit: count.parse().ok()?,
                found: 0,
            }),
            _ => Some(lines),
        })
}

fn fall_body(figure: f64, recorded: f64, reports: &[Report]) -> String {
    format!(
        "The coverage job measured {figure:.2} % of the project's lines, under the {recorded:.2} % \
         of `{ROW}` in `{MANIFEST}` and past its tolerance of 0.5 %. Read the \
         run's `coverage-report` for what no test runs now (ADR 0072). No merge fails on this.\n\n\
         {}",
        table(reports)
    )
}

fn first_body(figure: f64, reports: &[Report]) -> String {
    format!(
        "The coverage job measured {figure:.2} % of the project's lines, and `{ROW}` in \
         `{MANIFEST}` has no figure yet. In a pull request, unpack the run's \
         `coverage-report` into `target/coverage` and run `xtask register coverage --reports \
         target/coverage --write`, which writes it in the row. Later runs compare with it.\n\n{}",
        table(reports)
    )
}

fn table(reports: &[Report]) -> String {
    let mut table = "| Language | Lines run | Lines |\n|---|---|---|\n".to_owned();
    for report in reports {
        let _ = writeln!(
            table,
            "| {} | {} | {} |",
            report.language, report.lines.hit, report.lines.found
        );
    }
    table
}
