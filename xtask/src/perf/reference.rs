//! `drift.reference` (ADR 0140): each counted figure against a pinned
//! reference build, which `ci/perf-reference.toml` names: #1577's tuned build,
//! then each release tag. ADR 0071's comparison with the base sees one change
//! at a time, so steps under +5 % add up unseen; this one sees them. Per
//! ADR 0140's note of 2026-12-09, a figure past `budget::DRIFT_PERCENT` over
//! its reference (or past its `[[accepted]]` value plus
//! `budget::INCREASE_PERCENT` for benchmark figures) follows `budget::GATING`
//! (noted while `Informational`, failing when `Enforced`, where only an ADR
//! amendment the owner approves passes it); a reference that measured none of
//! the head's figures (`drift-reference-not-measured`) always fails as a
//! broken measurement; and an acceptance whose figure returned within 1.10×
//! (`drift-reference-acceptance-unneeded`) is always an informational note.
//! With no revision pinned, it reports that it has not run.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;

use crate::check::Finding;

use super::budget::{self, Gating};
use super::compare::Row;
use super::figure::{Figure, Measured, Sign, away_from_zero, hundredths, id};
use super::table;

/// The file that pins the reference build, relative to the repository.
pub(crate) const PIN_FILE: &str = "ci/perf-reference.toml";

/// The register's row, which every finding and the report name.
const ROW: &str = "drift.reference";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    /// The commit or tag of the reference build.
    revision: Option<String>,
    /// The figures an amendment of ADR 0140 the owner approved accepts over
    /// the limit. A release's pin starts the list again.
    #[serde(default)]
    accepted: Vec<Accepted>,
}

/// A figure the owner accepted over `budget::DRIFT_PERCENT`, by a note of
/// ADR 0140: it is held to `up_to` instead, with `budget::INCREASE_PERCENT`
/// (+5 %) for a benchmark figure (ADR 0140, note of 2026-12-09) and exact for
/// a non-benchmark figure.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Accepted {
    /// The figure's identifier, `<subject> <figure>`, as a finding names it.
    figure: String,
    /// The value the figure is held to.
    up_to: u64,
    /// Why the figure grew.
    cause: String,
    /// The note of ADR 0140 that records the owner's decision.
    decision: String,
}

impl Accepted {
    /// Whether `head` is past `up_to`, with `budget::INCREASE_PERCENT` (+5 %)
    /// for a benchmark figure (Callgrind's and DHAT's; ADR 0140, note of
    /// 2026-12-09) and exact for a size-limit entry's or a resident-memory
    /// peak.
    fn passed_by(&self, figure: Figure, head: u64) -> bool {
        if figure.is_benchmark() {
            budget::exceeds_increase_percent(self.up_to, head)
        } else {
            head > self.up_to
        }
    }
}

fn read(root: &Path) -> Result<Pin> {
    let text = std::fs::read_to_string(root.join(PIN_FILE))
        .with_context(|| format!("reading {PIN_FILE}"))?;
    toml::from_str(&text).with_context(|| format!("parsing {PIN_FILE}"))
}

/// The revision `root`'s pin file names, when it names one. A missing file
/// is an error: it is the gate's switch, and losing it must not stop the gate.
pub(crate) fn pinned(root: &Path) -> Result<Option<String>> {
    Ok(read(root)?.revision)
}

/// The figures `root`'s pin file accepts over the limit. A missing file
/// accepts none, which can only hold the head tighter; `pinned` fails on it.
/// A figure accepted twice is an error: which value held it would depend on
/// the entries' order.
pub(crate) fn accepted(root: &Path) -> Result<Vec<Accepted>> {
    if !root.join(PIN_FILE).exists() {
        return Ok(Vec::new());
    }
    let accepted = read(root)?.accepted;
    let mut figures = BTreeSet::new();
    if let Some(twice) = accepted
        .iter()
        .find(|accepted| !figures.insert(accepted.figure.as_str()))
    {
        anyhow::bail!("{PIN_FILE} accepts {} twice", twice.figure);
    }
    Ok(accepted)
}

/// One head figure against the reference.
pub(crate) struct Held<'a> {
    subject: &'a str,
    figure: Figure,
    /// `None` when the figure is new since the reference.
    reference: Option<u64>,
    head: u64,
    /// The pin file's acceptance of this figure, when it has one.
    accepted: Option<&'a Accepted>,
}

impl Held<'_> {
    /// Over its limit: past `budget::DRIFT_PERCENT` over its reference and,
    /// when accepted, past its accepted value too. Within the limit, an
    /// accepted figure is held to it alone, as its acceptance is no longer
    /// needed.
    fn over(&self) -> bool {
        self.reference.is_some_and(|reference| {
            budget::drifted(reference, self.head)
                && self
                    .accepted
                    .is_none_or(|accepted| accepted.passed_by(self.figure, self.head))
        })
    }

    /// Accepted over the limit, yet back within it: its acceptance is no
    /// longer needed.
    fn acceptance_unneeded(&self) -> bool {
        self.accepted.is_some()
            && self
                .reference
                .is_some_and(|reference| !budget::drifted(reference, self.head))
    }
}

/// The check's result, once the reports are read.
pub(crate) enum Check<'a> {
    /// No reference build was measured: none is pinned.
    NotRunYet,
    Compared(Vec<Held<'a>>),
}

/// Holds `rows`' figures to `reference`'s, each figure `accepted` names to
/// its accepted value; `None` when none was measured.
pub(crate) fn check<'a>(
    rows: &'a [Row],
    reference: Option<Vec<Measured>>,
    accepted: &'a [Accepted],
) -> Check<'a> {
    let Some(reference) = reference else {
        return Check::NotRunYet;
    };
    let reference: BTreeMap<String, u64> = reference
        .iter()
        .filter_map(|measured| measured.head_value().map(|value| (measured.id(), value)))
        .collect();
    Check::Compared(
        rows.iter()
            .filter_map(|row| {
                row.measured.head_value().map(|head| Held {
                    subject: &row.measured.subject,
                    figure: row.measured.figure,
                    reference: reference.get(&row.measured.id()).copied(),
                    head,
                    accepted: accepted
                        .iter()
                        .find(|accepted| accepted.figure == row.measured.id()),
                })
            })
            .collect(),
    )
}

/// The limit as a multiple, `1.10`.
fn limit() -> String {
    hundredths(i128::from(100 + budget::DRIFT_PERCENT), Sign::WhenNegative)
}

/// The figure as a multiple of its reference, rounded up so a figure over the
/// limit never shows as at it; `None` over a reference of 0.
fn multiple(reference: u64, head: u64) -> Option<String> {
    (reference != 0).then(|| {
        hundredths(
            away_from_zero(i128::from(head) * 100, i128::from(reference)),
            Sign::WhenNegative,
        )
    })
}

/// The check's section of the report.
pub(crate) fn render(check: &Check<'_>) -> String {
    let Check::Compared(held) = check else {
        return format!(
            "`{ROW}`: not run yet: `{PIN_FILE}` pins no reference build (#1577 pins its tuned build, ADR 0140).\n"
        );
    };
    let mut table = format!(
        "`{ROW}`: each figure at most {} times its pinned reference build's.\n\n\
         | Benchmark or entry | Figure | Reference | Head | Times | Verdict |\n\
         |---|---|---:|---:|---:|---|\n",
        limit()
    );
    for held in held {
        let (reference, times, verdict) = match held.reference {
            None => (
                "—".to_owned(),
                "—".to_owned(),
                "new since it, not compared".to_owned(),
            ),
            Some(reference) => (
                table::value(held.figure, reference),
                multiple(reference, held.head).unwrap_or_else(|| "—".to_owned()),
                verdict(held),
            ),
        };
        let _ = writeln!(
            table,
            "| {} | {} | {reference} | {} | {times} | {verdict} |",
            held.subject,
            held.figure,
            table::value(held.figure, held.head),
        );
    }
    table
}

/// A compared figure's verdict: over or within its limit, and for an
/// accepted figure, the value it is held to and why.
fn verdict(held: &Held<'_>) -> String {
    let over = if held.over() { "over" } else { "within" };
    match held.accepted {
        None => over.to_owned(),
        Some(_) if held.acceptance_unneeded() => {
            format!("{over}; its acceptance is no longer needed")
        }
        Some(accepted) => format!(
            "{over}: accepted up to {} ({}): {}",
            table::value(held.figure, accepted.up_to),
            accepted.decision,
            accepted.cause
        ),
    }
}

/// A reference that held none of the head's figures compared nothing: a broken
/// measurement, which always fails whatever `budget::GATING` says.
pub(crate) fn not_measured(check: &Check<'_>) -> Vec<Finding> {
    let Check::Compared(held) = check else {
        return Vec::new();
    };
    if !held.is_empty() && held.iter().all(|held| held.reference.is_none()) {
        vec![Finding::new(
            "drift-reference-not-measured",
            ROW,
            format!(
                "the pinned reference build measured none of the head's {} figures, so nothing was compared",
                held.len()
            ),
        )]
    } else {
        Vec::new()
    }
}

/// Each figure over its `drift.reference` limit, governed by `gating`
/// (ADR 0140, note of 2026-12-09).
pub(crate) fn drift(check: &Check<'_>, gating: Gating) -> Vec<Finding> {
    let Check::Compared(held) = check else {
        return Vec::new();
    };
    held.iter()
        .filter(|held| held.over())
        .filter_map(|held| {
            let measured = measured(held)?;
            let over = match held.accepted {
                Some(accepted) => format!(
                    "over its accepted {} ({}; {ROW})",
                    table::value(held.figure, accepted.up_to),
                    accepted.decision
                ),
                None => format!("over {} ({ROW})", limit()),
            };
            Some(Finding::new(
                "drift-reference",
                id(held.subject, held.figure),
                format!(
                    "{measured}, {over}; {}",
                    gating.remedy(
                        "no pull request accepts this: only an ADR amendment the owner approves does (ADR 0140)"
                    )
                ),
            ))
        })
        .collect()
}

/// Each acceptance whose figure returned within 1.10× of its reference:
/// advisory only, so a benchmark getting faster never fails a gate (ADR 0140,
/// note of 2026-12-09).
pub(crate) fn acceptance_unneeded(check: &Check<'_>) -> Vec<Finding> {
    let Check::Compared(held) = check else {
        return Vec::new();
    };
    held.iter()
        .filter(|held| held.acceptance_unneeded())
        .filter_map(|held| {
            Some(Finding::new(
                "drift-reference-acceptance-unneeded",
                id(held.subject, held.figure),
                format!(
                    "{}, within {} ({ROW}): remove its acceptance from {PIN_FILE}",
                    measured(held)?,
                    limit()
                ),
            ))
        })
        .collect()
}

/// The figure against its reference, `1250 is 1.25 times its reference's
/// 1000`; `None` for a figure new since the reference.
fn measured(held: &Held<'_>) -> Option<String> {
    let reference = held.reference?;
    let value = |value| table::value(held.figure, value);
    let figure = value(held.head);
    Some(match multiple(reference, held.head) {
        Some(times) => format!(
            "{figure} is {times} times its reference's {}",
            value(reference)
        ),
        None => format!("{figure} where its reference measured 0"),
    })
}

#[cfg(test)]
mod tests {
    use super::{Accepted, Check, Held, acceptance_unneeded, check, drift, not_measured};
    use crate::perf::budget::Gating;
    use crate::perf::compare::{self, Row};
    use crate::perf::figure::{Figure, HeadValue, Measured};

    const SUBJECT: &str = "goodfetch-frontier/instructions::frontier::push";

    fn row(subject: &str, figure: Figure, head: u64) -> Row {
        compare::row(Measured {
            subject: subject.to_owned(),
            figure,
            base: None,
            head: HeadValue::Measured(head),
        })
    }

    fn reference_measured(subject: &str, figure: Figure, value: u64) -> Measured {
        Measured {
            subject: subject.to_owned(),
            figure,
            base: None,
            head: HeadValue::Measured(value),
        }
    }

    fn accepted(figure: &str, up_to: u64) -> Accepted {
        Accepted {
            figure: figure.to_owned(),
            up_to,
            cause: "deliberate cost".to_owned(),
            decision: "ADR 0140, note of 2026-12-09".to_owned(),
        }
    }

    #[test]
    fn accepted_passed_by_allows_five_percent_on_benchmarks_and_exact_on_non_benchmarks() {
        let entry = accepted(&format!("{SUBJECT} instructions"), 1_200);
        for figure in [
            Figure::Instructions,
            Figure::TotalAllocations,
            Figure::TotalBytes,
            Figure::GlobalMaximumBytes,
        ] {
            assert!(
                !entry.passed_by(figure, 1_260),
                "{figure} at +5.00% of accepted must stay within tolerance"
            );
            assert!(
                entry.passed_by(figure, 1_261),
                "{figure} past +5.00% of accepted must exceed tolerance"
            );
        }

        let bundle = accepted("size-limit/collie-sdk brotli", 115_000);
        assert!(!bundle.passed_by(Figure::Brotli, 115_000));
        assert!(bundle.passed_by(Figure::Brotli, 115_001));
    }

    #[test]
    fn drift_honors_both_informational_and_enforced_gating_remedies() {
        let rows = [row(SUBJECT, Figure::Instructions, 1_250)];
        let checked = check(
            &rows,
            Some(vec![reference_measured(
                SUBJECT,
                Figure::Instructions,
                1_000,
            )]),
            &[],
        );

        let info = drift(&checked, Gating::Informational);
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].kind, "drift-reference");
        assert_eq!(info[0].subject, format!("{SUBJECT} instructions"));
        assert!(
            info[0]
                .message
                .contains("1250 is 1.25 times its reference's 1000, over 1.10"),
            "{}",
            info[0].message
        );
        assert!(
            info[0].message.contains("noted only:"),
            "informational remedy expected: {}",
            info[0].message
        );

        let enforced = drift(&checked, Gating::Enforced);
        assert_eq!(enforced.len(), 1);
        assert_eq!(enforced[0].kind, "drift-reference");
        assert!(
            enforced[0]
                .message
                .contains("no pull request accepts this: only an ADR amendment the owner approves does (ADR 0140)"),
            "enforced remedy expected: {}",
            enforced[0].message
        );
    }

    #[test]
    fn not_measured_flags_empty_reference_only() {
        assert!(not_measured(&Check::NotRunYet).is_empty());

        let rows = [row(SUBJECT, Figure::Instructions, 1_000)];
        let empty_ref = check(&rows, Some(Vec::new()), &[]);
        let findings = not_measured(&empty_ref);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "drift-reference-not-measured");
        assert_eq!(findings[0].subject, "drift.reference");
        assert!(drift(&empty_ref, Gating::Enforced).is_empty());
        assert!(acceptance_unneeded(&empty_ref).is_empty());

        let matching_ref = check(
            &rows,
            Some(vec![reference_measured(
                SUBJECT,
                Figure::Instructions,
                1_000,
            )]),
            &[],
        );
        assert!(not_measured(&matching_ref).is_empty());
    }

    #[test]
    fn acceptance_unneeded_reports_advisory_when_figure_returns_within_1_10x() {
        let entry = accepted(&format!("{SUBJECT} instructions"), 1_200);

        let within = Check::Compared(vec![Held {
            subject: SUBJECT,
            figure: Figure::Instructions,
            reference: Some(1_000),
            head: 1_100,
            accepted: Some(&entry),
        }]);
        let unneeded = acceptance_unneeded(&within);
        assert_eq!(unneeded.len(), 1);
        assert_eq!(unneeded[0].kind, "drift-reference-acceptance-unneeded");
        assert_eq!(unneeded[0].subject, format!("{SUBJECT} instructions"));
        assert!(drift(&within, Gating::Enforced).is_empty());

        let still_over = Check::Compared(vec![Held {
            subject: SUBJECT,
            figure: Figure::Instructions,
            reference: Some(1_000),
            head: 1_250,
            accepted: Some(&entry),
        }]);
        assert!(acceptance_unneeded(&still_over).is_empty());
        assert!(drift(&still_over, Gating::Enforced).is_empty());
    }
}
