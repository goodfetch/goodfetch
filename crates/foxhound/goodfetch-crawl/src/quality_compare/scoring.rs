//! Pure field-coverage aggregation, threshold evaluation, and verdict status
//! resolution for `run.compare_quality` (spec #4752, issue #4849).

use std::collections::BTreeSet;

use goodfetch_protocol::foxhound::quality_compare::{
    FieldCoverage, MAX_BASIS_POINTS, QualityFinding, QualityFindingSeverity, QualityPopulation,
    QualityStatus, QualityThresholds,
};
use goodfetch_protocol::run::Completeness;

use super::{ScannedRun, ratio_bps};

pub(super) fn build_field_coverage(
    requested_fields: &[String],
    current: &ScannedRun,
    comparable_history: &[&ScannedRun],
) -> Vec<FieldCoverage> {
    let fields: Vec<&String> = if requested_fields.is_empty() {
        std::iter::once(current)
            .chain(comparable_history.iter().copied())
            .flat_map(|run| run.field_counts.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        let mut seen = BTreeSet::new();
        requested_fields
            .iter()
            .filter(|field| seen.insert(*field))
            .collect()
    };

    let has_baseline = !comparable_history.is_empty();
    let baseline_den: u64 = comparable_history
        .iter()
        .map(|h| h.entry.records_inspected)
        .sum();
    let current_den = current.entry.records_inspected;

    fields
        .into_iter()
        .map(|field| {
            let num = current.field_counts.get(field).copied().unwrap_or(0);
            let cov = ratio_bps(num, current_den);
            let (base_num, base_den, base_cov, delta) = if has_baseline {
                let b_num: u64 = comparable_history
                    .iter()
                    .map(|h| h.field_counts.get(field).copied().unwrap_or(0))
                    .sum();
                let b_cov = ratio_bps(b_num, baseline_den);
                let delta = match (cov, b_cov) {
                    (Some(c), Some(b)) => {
                        Some(i32::try_from(c).unwrap_or(0) - i32::try_from(b).unwrap_or(0))
                    }
                    _ => None,
                };
                (Some(b_num), Some(baseline_den), b_cov, delta)
            } else {
                (None, None, None, None)
            };
            FieldCoverage {
                field: field.clone(),
                numerator: num,
                denominator: current_den,
                coverage_bps: cov,
                baseline_numerator: base_num,
                baseline_denominator: base_den,
                baseline_coverage_bps: base_cov,
                delta_bps: delta,
            }
        })
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "threshold evaluator aggregates current, history, and field coverage together"
)]
pub(super) fn evaluate_thresholds(
    thresholds: &QualityThresholds,
    population: QualityPopulation,
    current: &ScannedRun,
    all_history: &[ScannedRun],
    comparable_history: &[&ScannedRun],
    any_history_excluded: bool,
    field_coverage: &[FieldCoverage],
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    let severity = match population {
        QualityPopulation::Complete => QualityFindingSeverity::Reject,
        QualityPopulation::Sample => QualityFindingSeverity::Warn,
    };

    evaluate_current_error_thresholds(thresholds, severity, current, findings, suppressed_reasons);

    // Only a complete current Run may reject on field coverage or volume drops (#4849).
    if current.entry.completeness != Some(Completeness::Complete) {
        if thresholds.min_field_coverage_bps.is_some()
            || thresholds.max_field_drop_bps.is_some()
            || thresholds.max_volume_drop_bps.is_some()
        {
            let reason = match current.entry.completeness {
                Some(Completeness::Unverified) => "current_run_unverified",
                _ => "current_run_incomplete",
            };
            push_unique(suppressed_reasons, reason);
        }
        return;
    }

    evaluate_field_min_threshold(
        thresholds,
        severity,
        field_coverage,
        findings,
        suppressed_reasons,
    );
    evaluate_history_thresholds(
        thresholds,
        severity,
        current,
        all_history,
        comparable_history,
        any_history_excluded,
        field_coverage,
        findings,
        suppressed_reasons,
    );
}

fn evaluate_current_error_thresholds(
    thresholds: &QualityThresholds,
    severity: QualityFindingSeverity,
    current: &ScannedRun,
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    let Some(errors) = current.entry.errors.as_ref() else {
        return;
    };
    for (code, observed, limit, label) in [
        (
            "blocked_rate_exceeded",
            errors.blocked_bps,
            thresholds.max_blocked_bps,
            "Blocked response",
        ),
        (
            "error_rate_exceeded",
            errors.failed_bps,
            thresholds.max_error_bps,
            "Page failure",
        ),
        (
            "unavailable_rate_exceeded",
            errors.unavailable_bps,
            thresholds.max_unavailable_bps,
            "Response unavailable",
        ),
    ] {
        let Some(max_bps) = limit else { continue };
        let Some(obs_bps) = observed else {
            push_unique(suppressed_reasons, "zero_denominator");
            continue;
        };
        if obs_bps > max_bps {
            findings.push(QualityFinding {
                code: code.to_owned(),
                severity,
                field: None,
                observed_bps: obs_bps,
                threshold_bps: max_bps,
                baseline_bps: None,
                message: format!("{label} share {obs_bps} bps exceeded threshold {max_bps} bps."),
            });
        }
    }
}

fn evaluate_field_min_threshold(
    thresholds: &QualityThresholds,
    severity: QualityFindingSeverity,
    field_coverage: &[FieldCoverage],
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    let Some(min_bps) = thresholds.min_field_coverage_bps else {
        return;
    };
    if field_coverage.is_empty() {
        push_unique(suppressed_reasons, "zero_denominator");
        return;
    }
    for fc in field_coverage {
        let Some(cov) = fc.coverage_bps else {
            push_unique(suppressed_reasons, "zero_denominator");
            continue;
        };
        if cov < min_bps {
            findings.push(QualityFinding {
                code: "field_coverage_below_min".to_owned(),
                severity,
                field: Some(fc.field.clone()),
                observed_bps: cov,
                threshold_bps: min_bps,
                baseline_bps: fc.baseline_coverage_bps,
                message: format!(
                    "Field `{}` coverage {cov} bps fell below minimum {min_bps} bps.",
                    fc.field
                ),
            });
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "historical threshold evaluator compares current and baseline slices directly"
)]
fn evaluate_history_thresholds(
    thresholds: &QualityThresholds,
    severity: QualityFindingSeverity,
    current: &ScannedRun,
    all_history: &[ScannedRun],
    comparable_history: &[&ScannedRun],
    any_history_excluded: bool,
    field_coverage: &[FieldCoverage],
    findings: &mut Vec<QualityFinding>,
    suppressed_reasons: &mut Vec<String>,
) {
    if thresholds.max_field_drop_bps.is_none() && thresholds.max_volume_drop_bps.is_none() {
        return;
    }
    // Suppress historical conclusions whenever history is missing or any history
    // entry in the window is inaccessible/incomparable (#4849).
    if comparable_history.is_empty() || any_history_excluded {
        record_history_suppression(all_history, suppressed_reasons);
        return;
    }
    if let Some(max_drop) = thresholds.max_field_drop_bps {
        if field_coverage.is_empty() {
            push_unique(suppressed_reasons, "zero_denominator");
        } else {
            for fc in field_coverage {
                let (Some(cur), Some(base)) = (fc.coverage_bps, fc.baseline_coverage_bps) else {
                    push_unique(suppressed_reasons, "zero_denominator");
                    continue;
                };
                let drop = base.saturating_sub(cur);
                if drop > max_drop {
                    findings.push(QualityFinding {
                        code: "field_coverage_drop".to_owned(),
                        severity,
                        field: Some(fc.field.clone()),
                        observed_bps: drop,
                        threshold_bps: max_drop,
                        baseline_bps: Some(base),
                        message: format!(
                            "Field `{}` coverage dropped by {drop} bps (from {base} to {cur}), exceeding {max_drop} bps.",
                            fc.field
                        ),
                    });
                }
            }
        }
    }
    if let Some(max_vol_drop) = thresholds.max_volume_drop_bps {
        let count = u64::try_from(comparable_history.len()).unwrap_or(1);
        let base_sum: u64 = comparable_history
            .iter()
            .filter_map(|h| h.entry.records_total)
            .sum();
        let cur_total = current.entry.records_total.unwrap_or(0);
        if base_sum == 0 {
            push_unique(suppressed_reasons, "zero_denominator");
        } else {
            let scaled_cur = u128::from(cur_total).saturating_mul(u128::from(count));
            let base_u128 = u128::from(base_sum);
            let drop_bps = if scaled_cur >= base_u128 {
                0_u32
            } else {
                let diff = base_u128.saturating_sub(scaled_cur);
                let bps = diff.saturating_mul(u128::from(MAX_BASIS_POINTS)) / base_u128;
                u32::try_from(bps).unwrap_or(MAX_BASIS_POINTS)
            };
            if drop_bps > max_vol_drop {
                findings.push(QualityFinding {
                    code: "volume_drop".to_owned(),
                    severity,
                    field: None,
                    observed_bps: drop_bps,
                    threshold_bps: max_vol_drop,
                    baseline_bps: Some(MAX_BASIS_POINTS),
                    message: format!(
                        "Record volume dropped by {drop_bps} bps vs comparable history, exceeding {max_vol_drop} bps."
                    ),
                });
            }
        }
    }
}

pub(super) fn record_history_suppression(
    all_history: &[ScannedRun],
    suppressed_reasons: &mut Vec<String>,
) {
    if all_history.is_empty() {
        push_unique(suppressed_reasons, "missing_history");
        return;
    }
    for h in all_history {
        if let Some(reason) = &h.entry.exclusion_reason {
            push_unique(suppressed_reasons, reason);
        }
    }
    if suppressed_reasons.is_empty() {
        push_unique(suppressed_reasons, "stale_or_incomparable_history");
    }
}

pub(super) fn resolve_status(
    findings: &[QualityFinding],
    suppressed_reasons: &[String],
) -> QualityStatus {
    if findings
        .iter()
        .any(|f| f.severity == QualityFindingSeverity::Reject)
    {
        QualityStatus::Rejected
    } else if !findings.is_empty() {
        QualityStatus::Warned
    } else if !suppressed_reasons.is_empty() {
        QualityStatus::Suppressed
    } else {
        QualityStatus::Passed
    }
}

pub(super) fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|existing| existing == item) {
        list.push(item.to_owned());
    }
}
