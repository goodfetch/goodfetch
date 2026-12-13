//! Each measured figure against its limits: its increase over the base's
//! figure, which a pull request may accept, and its ceiling, which nothing
//! passes. A figure with no base is reported, never gated; an improvement
//! is reported, never gated.

use super::budget;
use super::figure::{Figure, HeadValue, Measured, away_from_zero};

/// How far a figure may grow over the base's before it trips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Increase {
    Percent(u64),
    Bytes(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limit {
    pub(crate) increase: Increase,
    /// The largest value the figure may reach, whatever the pull request
    /// says: its ceiling of `budget::ceilings`, when one names the figure.
    pub(crate) ceiling: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Within,
    /// Below the base's figure: reported, never gated.
    Improved,
    /// No figure of the base to compare with: reported, never gated.
    New,
    /// Past its increase threshold, with no acceptance yet.
    Tripped,
    /// Past its increase threshold, listed in the pull request's accepted
    /// "Performance change" section.
    Accepted,
    /// Over its ceiling.
    OverCeiling,
    /// Present on the base, disappeared from the head: fails unless explicitly waived.
    Removed,
    /// Expected on the head, failed to produce measurements: fails unless explicitly waived.
    Missing,
}

pub(crate) struct Row {
    pub(crate) measured: Measured,
    pub(crate) limit: Limit,
    pub(crate) verdict: Verdict,
}

impl Row {
    /// The head's growth over the base's figure, when both base and head have one.
    pub(crate) fn change(&self) -> Option<i128> {
        let head = self.measured.head_value()?;
        self.measured
            .base
            .map(|base| i128::from(head) - i128::from(base))
    }

    /// The change in the unit the threshold uses, rounded away from zero
    /// so the figure a "Performance change" section copies is never under
    /// the measured one: hundredths of a percent, or bytes in tens (a
    /// hundredth of a kB).
    pub(crate) fn listed_change(&self) -> Option<i128> {
        let change = self.change()?;
        let base = i128::from(self.measured.base?);
        match self.limit.increase {
            Increase::Percent(_) if base == 0 => None,
            Increase::Percent(_) => Some(away_from_zero(change * 10_000, base)),
            Increase::Bytes(_) => Some(away_from_zero(change, 10)),
        }
    }
}

/// The limits a figure is held to.
pub(crate) fn limit(measured: &Measured) -> Limit {
    let increase = match measured.figure {
        Figure::Brotli => Increase::Bytes(budget::BUNDLE_INCREASE_BYTES),
        Figure::Instructions
        | Figure::TotalAllocations
        | Figure::TotalBytes
        | Figure::GlobalMaximumBytes
        | Figure::WireBytes
        | Figure::ResidentMemory => Increase::Percent(budget::INCREASE_PERCENT),
    };
    Limit {
        increase,
        ceiling: budget::figure_ceiling(&measured.subject, measured.figure),
    }
}

pub(crate) fn row(measured: Measured) -> Row {
    let limit = limit(&measured);
    let verdict = verdict(&measured, limit);
    Row {
        measured,
        limit,
        verdict,
    }
}

/// Ensures every expected `(subject, figure)` is represented: any expected
/// entry absent from `measured` is appended with [`HeadValue::Missing`], and
/// any expected entry marked [`HeadValue::Removed`] is upgraded to
/// [`HeadValue::Missing`] because it was expected on head rather than removed.
pub(crate) fn apply_expected(measured: &mut Vec<Measured>, expected: &[(String, Figure)]) {
    for (subject, figure) in expected {
        if let Some(existing) = measured
            .iter_mut()
            .find(|item| item.subject == *subject && item.figure == *figure)
        {
            if existing.head == HeadValue::Removed {
                existing.head = HeadValue::Missing;
            }
        } else {
            measured.push(Measured {
                subject: subject.clone(),
                figure: *figure,
                base: None,
                head: HeadValue::Missing,
            });
        }
    }
}

fn verdict(measured: &Measured, limit: Limit) -> Verdict {
    let head = match measured.head {
        HeadValue::Removed => return Verdict::Removed,
        HeadValue::Missing => return Verdict::Missing,
        HeadValue::Measured(head) => head,
    };
    if limit.ceiling.is_some_and(|ceiling| head > ceiling) {
        return Verdict::OverCeiling;
    }
    let Some(base) = measured.base else {
        return Verdict::New;
    };
    let tripped = match limit.increase {
        Increase::Percent(percent) => {
            u128::from(head) * 100 > u128::from(base) * u128::from(100 + percent)
        }
        Increase::Bytes(bytes) => head > base.saturating_add(bytes),
    };
    if tripped {
        Verdict::Tripped
    } else if head < base {
        Verdict::Improved
    } else {
        Verdict::Within
    }
}

#[cfg(test)]
mod tests {
    use super::{Verdict, apply_expected, row};
    use crate::acceptance::Acceptance;
    use crate::perf::figure::{Figure, HeadValue, Measured};
    use crate::perf::{admission, pull_request, table};

    #[test]
    fn removed_and_missing_head_values_produce_explicit_verdicts_with_no_change() {
        let removed = row(Measured {
            subject: "goodfetch-frontier/instructions::frontier::old".to_owned(),
            figure: Figure::Instructions,
            base: Some(100_000),
            head: HeadValue::Removed,
        });
        assert_eq!(removed.verdict, Verdict::Removed);
        assert_eq!(removed.change(), None);
        assert_eq!(removed.listed_change(), None);

        let missing = row(Measured {
            subject: "goodfetch-frontier/instructions::frontier::broken".to_owned(),
            figure: Figure::Instructions,
            base: Some(100_000),
            head: HeadValue::Missing,
        });
        assert_eq!(missing.verdict, Verdict::Missing);
        assert_eq!(missing.change(), None);
        assert_eq!(missing.listed_change(), None);
    }

    #[test]
    fn apply_expected_adds_missing_rows_and_upgrades_removed_expected_rows() {
        let mut measured = vec![
            Measured {
                subject: "goodfetch-frontier/instructions::frontier::present".to_owned(),
                figure: Figure::Instructions,
                base: Some(1_000),
                head: HeadValue::Measured(1_010),
            },
            Measured {
                subject: "goodfetch-frontier/instructions::frontier::was_removed".to_owned(),
                figure: Figure::Instructions,
                base: Some(2_000),
                head: HeadValue::Removed,
            },
        ];
        apply_expected(
            &mut measured,
            &[
                (
                    "goodfetch-frontier/instructions::frontier::present".to_owned(),
                    Figure::Instructions,
                ),
                (
                    "goodfetch-frontier/instructions::frontier::was_removed".to_owned(),
                    Figure::Instructions,
                ),
                (
                    "goodfetch-frontier/instructions::frontier::never_emitted".to_owned(),
                    Figure::Instructions,
                ),
            ],
        );

        let rows: Vec<_> = measured.into_iter().map(row).collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].verdict, Verdict::Within);
        assert_eq!(rows[1].verdict, Verdict::Missing);
        assert_eq!(rows[1].measured.base, Some(2_000));
        assert_eq!(rows[2].verdict, Verdict::Missing);
        assert_eq!(rows[2].measured.base, None);
    }

    #[test]
    fn table_renders_removed_and_missing_rows_with_dashes_and_explicit_labels() {
        let rows = vec![
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::old".to_owned(),
                figure: Figure::Instructions,
                base: Some(50_000),
                head: HeadValue::Removed,
            }),
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::broken".to_owned(),
                figure: Figure::Instructions,
                base: None,
                head: HeadValue::Missing,
            }),
        ];
        let rendered = table::render(&rows);
        assert!(
            rendered.contains(
                "| goodfetch-frontier/instructions::frontier::old | instructions | 50000 | — | — | +5% | removed |"
            ),
            "unexpected table:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "| goodfetch-frontier/instructions::frontier::broken | instructions | — | — | — | +5% | missing |"
            ),
            "unexpected table:\n{rendered}"
        );
    }

    #[test]
    fn pull_request_waiver_matches_exact_status_with_reason_and_rejects_mismatches() {
        let acceptance: Acceptance = serde_json::from_value(serde_json::json!({
            "section": [
                "- goodfetch-frontier/instructions::frontier::old instructions: removed, superseded by batch bench",
                "- goodfetch-frontier/instructions::frontier::flaky instructions: missing, counters unavailable",
                "- goodfetch-frontier/instructions::frontier::wrong_status instructions: removed, wrong status",
                "- goodfetch-frontier/instructions::frontier::no_reason instructions: removed"
            ],
            "accepted_on_head": true
        }))
        .expect("parse acceptance fixture");

        let mut rows = vec![
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::old".to_owned(),
                figure: Figure::Instructions,
                base: Some(50_000),
                head: HeadValue::Removed,
            }),
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::flaky".to_owned(),
                figure: Figure::Instructions,
                base: Some(50_000),
                head: HeadValue::Missing,
            }),
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::wrong_status".to_owned(),
                figure: Figure::Instructions,
                base: Some(50_000),
                head: HeadValue::Missing,
            }),
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::no_reason".to_owned(),
                figure: Figure::Instructions,
                base: Some(50_000),
                head: HeadValue::Removed,
            }),
        ];

        pull_request::accept(&mut rows, &acceptance);
        assert_eq!(rows[0].verdict, Verdict::Accepted);
        assert_eq!(rows[1].verdict, Verdict::Accepted);
        assert_eq!(
            rows[2].verdict,
            Verdict::Missing,
            "a `removed` waiver must not waive a `missing` benchmark"
        );
        assert_eq!(
            rows[3].verdict,
            Verdict::Removed,
            "a waiver without a reason must not be accepted"
        );
    }

    #[test]
    fn admission_excludes_removed_and_missing_rows() {
        let dir = tempfile::tempdir().expect("invariant: tempdir");
        let rows = vec![
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::old".to_owned(),
                figure: Figure::Instructions,
                base: Some(50_000),
                head: HeadValue::Removed,
            }),
            row(Measured {
                subject: "goodfetch-frontier/instructions::frontier::broken".to_owned(),
                figure: Figure::Instructions,
                base: None,
                head: HeadValue::Missing,
            }),
        ];
        let admissions = admission::read(&rows, dir.path()).expect("read empty admission folder");
        assert!(
            admissions.is_empty(),
            "Removed and Missing rows must never enter new-benchmark admission"
        );
    }
}
