//! Check consecutive jobs dispatched through a single warm adapter session.

use super::ValidateScenarioReport;
use crate::competitor::LifecycleKind;
use crate::schema::MicroError;

pub(super) fn check_jobs(
    arm: &str,
    scenario: &str,
    mut run: impl FnMut(&str) -> Result<ValidateScenarioReport, MicroError>,
) -> Result<ValidateScenarioReport, MicroError> {
    let mut report = run(&format!("validate-{scenario}-warm-1"))?;
    // Access checks have their own task budget. Workload validation must
    // also verify the next job in the same process, after a site reset.
    if scenario == "w8-antibot" || report.jobs_checked == 0 {
        return Ok(report);
    }
    let next = run(&format!("validate-{scenario}-warm-2"))?;
    report.jobs_checked += next.jobs_checked;
    report.jobs.extend(next.jobs);
    report.adapter_pages = report.adapter_pages.min(next.adapter_pages);
    report.observed_pages = report.observed_pages.min(next.observed_pages);
    report.surviving_children = report
        .surviving_children
        .saturating_add(next.surviving_children);
    report.oracle_ok &= next.oracle_ok;
    report.guarantees_ok &= next.guarantees_ok;
    report.functional_smoke_ok &= next.functional_smoke_ok;
    for reason in next.comparison_ineligible {
        if !report.comparison_ineligible.contains(&reason) {
            report.comparison_ineligible.push(reason);
        }
    }
    report.same_work_ok &= next.same_work_ok;
    report.passed &= next.passed;
    report.violations.extend(
        next.violations
            .into_iter()
            .map(|message| format!("job 2: {message}")),
    );
    if !matches!(scenario, "browser" | "rendered") {
        return Ok(report);
    }
    let violations = if let [first, second] = report.jobs.as_slice()
        && let (Some(a), Some(b)) = (&first.rendered_lifetime, &second.rendered_lifetime)
    {
        use crate::witness::rendered::{expected_lifetime_condition, verify_lifecycle_sequence};
        verify_lifecycle_sequence(
            LifecycleKind::Warm,
            &[a, b],
            expected_lifetime_condition(arm, LifecycleKind::Warm),
        )
        .violations
    } else {
        vec!["could not verify both warm browser jobs".to_owned()]
    };
    if !violations.is_empty() {
        report.guarantees_ok = false;
        report.same_work_ok = false;
        report.functional_smoke_ok = false;
        report.passed = false;
        report.violations.extend(violations);
    }
    Ok(report)
}
