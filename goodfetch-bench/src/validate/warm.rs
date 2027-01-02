//! Check consecutive jobs dispatched through a single warm adapter session.

use super::ValidateScenarioReport;
use crate::adapter::{ServiceScope, TeardownFailure, append_failed_reason};
use crate::competitor::LifecycleKind;
use crate::schema::MicroError;

impl ValidateScenarioReport {
    pub(super) fn stops_dispatch(&self) -> bool {
        self.teardown_error.is_some()
            || (self.lifecycle == LifecycleKind::Warm
                && self
                    .jobs
                    .iter()
                    .any(|job| job.adapter_reported_success.is_none()))
    }

    pub(super) fn record_shutdown(&mut self, failure: TeardownFailure) {
        failure.account(&mut self.surviving_children);
        self.fail_teardown(failure.detail);
    }

    pub(super) fn finish_service(&mut self, service: ServiceScope, violations: &mut Vec<String>) {
        let Some(inspection) = service.finish() else {
            return;
        };
        inspection.account(&mut self.surviving_children);
        if let Some(detail) = inspection.detail {
            violations.push(detail.clone());
            self.fail_teardown(detail);
        }
    }

    pub(super) fn fail_teardown(&mut self, reason: String) {
        append_failed_reason(&mut self.teardown_error, &reason);
        self.oracle_ok = false;
        self.fail_checks(reason);
    }

    fn fail_checks(&mut self, reason: String) {
        self.guarantees_ok = false;
        self.same_work_ok = false;
        self.functional_smoke_ok = false;
        self.passed = false;
        self.violations.push(reason);
    }
}

pub(super) fn check_jobs(
    arm: &str,
    scenario: &str,
    mut run: impl FnMut(&str) -> Result<ValidateScenarioReport, MicroError>,
) -> Result<ValidateScenarioReport, MicroError> {
    let mut report = run(&format!("validate-{scenario}-warm-1"))?;
    // Access checks have their own task budget. Workload validation must
    // also verify the next job in the same process, after a site reset.
    if scenario == "w8-antibot" || report.jobs_checked == 0 || report.teardown_error.is_some() {
        return Ok(report);
    }
    // A missing or malformed reply closes the warm session. A complete
    // reply with ok=false still allows the next dispatch.
    if report
        .jobs
        .first()
        .is_some_and(|job| job.adapter_reported_success.is_none())
    {
        report.fail_checks(
            "warm validation incomplete because the session closed before job 2".into(),
        );
        return Ok(report);
    }
    let next = run(&format!("validate-{scenario}-warm-2"))?;
    report.jobs_checked += next.jobs_checked;
    report.jobs.extend(next.jobs);
    report.teardown_error = next.teardown_error;
    if next.jobs_checked > 0 {
        report.adapter_pages = report.adapter_pages.min(next.adapter_pages);
        report.observed_pages = report.observed_pages.min(next.observed_pages);
    }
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
    for reason in violations {
        report.fail_checks(reason);
    }
    Ok(report)
}
