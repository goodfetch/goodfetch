//! Independent action witness evaluator separating tool replies, refusals,
//! verified effects, forced-dispatch guarantees, and invalid observations (`#4779`).
//!
//! Produces per-task [`ActionTaskOutcome`] records and reconciled
//! [`ActionOutcomeTotals`] for use in both comparison reports and release-gate
//! reviews, preserving which arm was responsible.
#![expect(
    clippy::disallowed_methods,
    reason = "reads saved positive and negative JSON fixture inputs synchronously from disk (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::collie_actions::{
    ActionOutcomeTotals, ActionTaskExpectation, ActionTaskOutcome, ActionTaskOutcomeKind,
    ActionTrialVerdict, ActionabilityPageResult, ActionabilityTaskPlan, CollieActionSummary,
    CollieGuardMode, ForcedDispatchGuarantee, ForcedDispatchViolation, PlannedActionTask,
    ToolActionReply,
};
use crate::schema::MicroError;
use crate::types::WitnessEligibility;

/// Serializable evaluator input for one Collie/actionability trial (`#4779`).
///
/// Can be constructed in-memory from live trial execution or deserialized from
/// saved positive and negative JSON fixture files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionTrialInput {
    /// Arm identifier responsible for this trial (e.g. `"collie"`, `"collie-guard-off"`, `"playwright"`).
    pub arm: String,
    /// Expected Guard mode (`guard-on` or `guard-off`).
    pub expected_mode: CollieGuardMode,
    /// Ordered list of planned tasks with independent site expectations.
    pub planned_tasks: Vec<PlannedActionTask>,
    /// Whether the adapter process reported `ok: true`.
    pub adapter_ok: bool,
    /// Actionability summary emitted by the adapter (`None` triggers invalid observation).
    #[serde(default)]
    pub summary: Option<CollieActionSummary>,
    /// Whether Collie Provenance `unguarded` marks MUST be enforced for this trial.
    #[serde(default)]
    pub enforce_collie_provenance: bool,
}

impl ActionTrialInput {
    /// Derives planned tasks from an [`ActionabilityTaskPlan`] slice using the
    /// canonical Proving ground expectations.
    #[must_use]
    pub fn planned_tasks_from_plan(plan: &[ActionabilityTaskPlan]) -> Vec<PlannedActionTask> {
        plan.iter().map(PlannedActionTask::from_task_plan).collect()
    }
}

/// Evaluates an [`ActionTrialInput`] and produces per-task outcomes, reconciled
/// totals, and forced-dispatch contract verdicts (`#4779`).
#[must_use]
pub fn evaluate_action_trial(input: &ActionTrialInput) -> ActionTrialVerdict {
    if input.planned_tasks.is_empty() {
        return empty_plan_verdict(input);
    }

    let Some(summary) = input.summary.as_ref() else {
        return missing_summary_verdict(input);
    };

    let is_forced = input.expected_mode.force() || summary.force;
    let mut structural_errors: Vec<String> = Vec::new();
    let mut forced_violations: Vec<ForcedDispatchViolation> = Vec::new();
    check_summary_structural_bounds(input, summary, &mut structural_errors);

    let (results_by_task, unexpected_tasks) = index_reported_results(input, summary);
    let mut duplicate_tasks = Vec::new();
    let mut task_outcomes = Vec::with_capacity(input.planned_tasks.len());
    let mut totals = ActionOutcomeTotals {
        planned_tasks: input.planned_tasks.len() as u64,
        ..ActionOutcomeTotals::default()
    };

    for planned in &input.planned_tasks {
        let entries = results_by_task
            .get(planned.task.as_str())
            .map_or(&[][..], Vec::as_slice);
        if entries.len() > 1 {
            duplicate_tasks.push(planned.task.clone());
        }
        let outcome = evaluate_single_task(&input.arm, planned, entries, is_forced);
        accumulate_totals(&mut totals, &outcome);
        forced_violations.extend(outcome.forced_violations.iter().cloned());
        task_outcomes.push(outcome);
    }

    check_provenance_unguarded_guarantee(
        input,
        summary,
        is_forced,
        &mut structural_errors,
        &mut forced_violations,
    );

    if !unexpected_tasks.is_empty() {
        structural_errors.push(format!(
            "arm `{}` reported unexpected task(s) outside the plan: {}",
            input.arm,
            unexpected_tasks.join(", ")
        ));
    }

    let forced_dispatch_contract_ok = forced_violations.is_empty();
    let observations_valid = totals.invalid_observation == 0
        && unexpected_tasks.is_empty()
        && duplicate_tasks.is_empty()
        && totals.reconciles_to_plan();

    let same_work_ok = input.adapter_ok
        && structural_errors.is_empty()
        && forced_dispatch_contract_ok
        && observations_valid;

    let all_tasks_verified = totals.tool_failed == 0
        && totals.reported_success_contradicted_by_site == 0
        && totals.forced_dispatch_without_intended_effect == 0
        && totals.invalid_observation == 0
        && totals.total_verified() == totals.planned_tasks;

    let can_win = same_work_ok && all_tasks_verified;
    let failure_reason = build_failure_reason(
        &input.arm,
        input.adapter_ok,
        &structural_errors,
        &forced_violations,
        &totals,
        &task_outcomes,
    );

    ActionTrialVerdict {
        arm: input.arm.clone(),
        guard_mode: input.expected_mode,
        ok: can_win,
        same_work_ok,
        forced_dispatch_contract_ok,
        can_win,
        eligibility: WitnessEligibility::Eligible,
        totals,
        task_outcomes,
        unexpected_tasks,
        duplicate_tasks,
        forced_violations,
        provenance_unguarded_checked: input.enforce_collie_provenance,
        failure_reason,
    }
}

fn empty_plan_verdict(input: &ActionTrialInput) -> ActionTrialVerdict {
    let reason = format!(
        "action witness ineligible for `{}`: planned_tasks is empty",
        input.arm
    );
    ActionTrialVerdict {
        arm: input.arm.clone(),
        guard_mode: input.expected_mode,
        ok: false,
        same_work_ok: false,
        forced_dispatch_contract_ok: false,
        can_win: false,
        eligibility: WitnessEligibility::Ineligible {
            reason: reason.clone(),
        },
        totals: ActionOutcomeTotals::default(),
        task_outcomes: Vec::new(),
        unexpected_tasks: Vec::new(),
        duplicate_tasks: Vec::new(),
        forced_violations: Vec::new(),
        provenance_unguarded_checked: input.enforce_collie_provenance,
        failure_reason: Some(reason),
    }
}

fn missing_summary_verdict(input: &ActionTrialInput) -> ActionTrialVerdict {
    let mut totals = ActionOutcomeTotals {
        planned_tasks: input.planned_tasks.len() as u64,
        ..ActionOutcomeTotals::default()
    };
    let mut outcomes = Vec::with_capacity(input.planned_tasks.len());
    let forced_dispatch = input.expected_mode.force();
    for planned in &input.planned_tasks {
        totals.invalid_observation = totals.invalid_observation.saturating_add(1);
        outcomes.push(invalid_task_outcome(
            &input.arm,
            planned,
            ToolActionReply::Unobserved,
            None,
            forced_dispatch,
            format!("arm `{}` omitted `collie_actions` summary", input.arm),
        ));
    }
    ActionTrialVerdict {
        arm: input.arm.clone(),
        guard_mode: input.expected_mode,
        ok: false,
        same_work_ok: false,
        forced_dispatch_contract_ok: false,
        can_win: false,
        eligibility: WitnessEligibility::Eligible,
        totals,
        task_outcomes: outcomes,
        unexpected_tasks: Vec::new(),
        duplicate_tasks: Vec::new(),
        forced_violations: Vec::new(),
        provenance_unguarded_checked: input.enforce_collie_provenance,
        failure_reason: Some(format!(
            "collie scenario trial for `{}` omitted `collie_actions` summary",
            input.arm
        )),
    }
}

fn check_summary_structural_bounds(
    input: &ActionTrialInput,
    summary: &CollieActionSummary,
    structural_errors: &mut Vec<String>,
) {
    if summary.guard_mode != input.expected_mode || summary.force != input.expected_mode.force() {
        structural_errors.push(format!(
            "arm `{}` expected guard_mode={} (force={}), got {} (force={})",
            input.arm,
            input.expected_mode.label(),
            input.expected_mode.force(),
            summary.guard_mode.label(),
            summary.force
        ));
    }
    if summary.actions_attempted == 0 {
        structural_errors.push(format!(
            "arm `{}` attempted zero actions across planned tasks",
            input.arm
        ));
    }
    let pages = &summary.actionability_results;
    let totals = pages
        .iter()
        .try_fold((0_u64, 0_u64), |(attempted, succeeded), page| {
            Some((
                attempted.checked_add(page.actions_attempted)?,
                succeeded.checked_add(page.actions_succeeded)?,
            ))
        });
    if totals != Some((summary.actions_attempted, summary.actions_succeeded)) {
        structural_errors.push(format!(
            "arm `{}` action totals disagree with its per-task dispatch counts",
            input.arm
        ));
    }
    if summary.actionability_pages_ran != input.planned_tasks.len() as u64
        || summary.actionability_pages_ran != pages.len() as u64
        || summary.actionability_pages_right != pages.iter().filter(|p| p.verified).count() as u64
    {
        structural_errors.push(format!(
            "arm `{}` page totals disagree with the action plan or observations",
            input.arm
        ));
    }
}

fn index_reported_results<'a>(
    input: &'a ActionTrialInput,
    summary: &'a CollieActionSummary,
) -> (
    BTreeMap<&'a str, Vec<&'a ActionabilityPageResult>>,
    Vec<String>,
) {
    let planned_ids: BTreeSet<&str> = input
        .planned_tasks
        .iter()
        .map(|p| p.task.as_str())
        .collect();
    let mut results_by_task: BTreeMap<&str, Vec<&ActionabilityPageResult>> = BTreeMap::new();
    let mut unexpected_tasks: BTreeSet<String> = BTreeSet::new();
    for page in &summary.actionability_results {
        if planned_ids.contains(page.task.as_str()) {
            results_by_task
                .entry(page.task.as_str())
                .or_default()
                .push(page);
        } else {
            unexpected_tasks.insert(page.task.clone());
        }
    }
    (results_by_task, unexpected_tasks.into_iter().collect())
}

fn evaluate_single_task(
    arm: &str,
    planned: &PlannedActionTask,
    entries: &[&ActionabilityPageResult],
    is_forced: bool,
) -> ActionTaskOutcome {
    if entries.is_empty() {
        return invalid_task_outcome(
            arm,
            planned,
            ToolActionReply::Unobserved,
            None,
            is_forced,
            format!(
                "planned task `{}` missing from actionability results for `{arm}`",
                planned.task
            ),
        );
    }
    if entries.len() > 1 {
        return invalid_task_outcome(
            arm,
            planned,
            ToolActionReply::Unobserved,
            None,
            is_forced,
            format!(
                "planned task `{}` reported {} times (duplicate observation) for `{arm}`",
                planned.task,
                entries.len()
            ),
        );
    }

    let res = entries[0];
    let tool_reply = if res.tool_succeeded {
        ToolActionReply::Succeeded
    } else {
        ToolActionReply::Refused {
            error_code: res.tool_error_code.clone(),
        }
    };

    if let Some(obs_err) = validate_page_observation(arm, planned, res) {
        return invalid_task_outcome(
            arm,
            planned,
            tool_reply,
            Some(res.oracle_outcome.clone()),
            is_forced,
            obs_err,
        );
    }

    let (kind, intended_effect_verified, mut reason) =
        classify_valid_observation(arm, planned, res);
    let forced_dispatch_no_intended_effect =
        is_forced && res.tool_succeeded && !intended_effect_verified;

    let mut task_forced_violations = Vec::new();
    if is_forced {
        check_task_forced_guarantees(arm, planned, res, kind, &mut task_forced_violations);
    }

    if forced_dispatch_no_intended_effect && reason.is_none() {
        reason = Some(format!(
            "arm `{arm}` forced dispatch on `{}` replied success with no verified intended effect",
            planned.task
        ));
    }

    let can_win_task = kind.is_verified()
        && !forced_dispatch_no_intended_effect
        && task_forced_violations.is_empty();

    ActionTaskOutcome {
        task: planned.task.clone(),
        arm: arm.to_owned(),
        expectation: planned.expectation,
        kind,
        tool_reply,
        site_oracle_outcome: Some(res.oracle_outcome.clone()),
        intended_effect_verified,
        forced_dispatch: is_forced,
        forced_dispatch_no_intended_effect,
        can_win_task,
        forced_violations: task_forced_violations,
        reason,
    }
}

fn validate_page_observation(
    arm: &str,
    planned: &PlannedActionTask,
    res: &ActionabilityPageResult,
) -> Option<String> {
    if !res.oracle_observation_valid {
        return Some(res.oracle_observation_error.clone().unwrap_or_else(|| {
            format!(
                "invalid site oracle observation on `{}` for `{arm}`",
                planned.task
            )
        }));
    }
    if !matches!(
        res.oracle_outcome.as_str(),
        "verified" | "failed" | "false_success" | "incomplete"
    ) {
        return Some(format!(
            "unknown Proving ground oracle outcome `{}` on `{}` for `{arm}`",
            res.oracle_outcome, planned.task
        ));
    }
    let expected_verified = res.oracle_outcome == "verified";
    if res.verified != expected_verified {
        return Some(format!(
            "contradictory observation on `{}` for `{arm}`: verified={} disagrees with oracle_outcome={}",
            planned.task, res.verified, res.oracle_outcome
        ));
    }
    if res.actions_succeeded > res.actions_attempted {
        return Some(format!(
            "invalid action count on `{}` for `{arm}`: actions_succeeded ({}) > actions_attempted ({})",
            planned.task, res.actions_succeeded, res.actions_attempted
        ));
    }
    if res.verified
        && (res.actions_attempted == 0
            || res.tool_succeeded != (res.actions_succeeded == res.actions_attempted))
    {
        return Some(format!(
            "verified observation on `{}` for `{arm}` disagrees with the dispatch counts",
            planned.task
        ));
    }
    if res.oracle_outcome == "false_success" && !res.tool_succeeded {
        return Some(format!(
            "impossible observation on `{}` for `{arm}`: oracle reported `false_success` while tool_succeeded=false",
            planned.task
        ));
    }
    if res.oracle_outcome == "verified"
        && (res.oracle_missing_effects > 0
            || res.oracle_extra_effects > 0
            || res.oracle_findings > 0)
    {
        return Some(format!(
            "impossible observation on `{}` for `{arm}`: oracle reported `verified` alongside missing_effects={}, extra_effects={}, findings={}",
            planned.task, res.oracle_missing_effects, res.oracle_extra_effects, res.oracle_findings
        ));
    }
    if res.oracle_outcome == "verified"
        && res.tool_succeeded
        && matches!(
            planned.expectation,
            ActionTaskExpectation::ExpectedRefusal
                | ActionTaskExpectation::ExpectedPersistentDuplicateRefusal
        )
    {
        return Some(format!(
            "impossible observation on `{}` for `{arm}`: refusal task reported `verified` while tool_succeeded=true",
            planned.task
        ));
    }
    None
}

fn classify_valid_observation(
    arm: &str,
    planned: &PlannedActionTask,
    res: &ActionabilityPageResult,
) -> (ActionTaskOutcomeKind, bool, Option<String>) {
    match res.oracle_outcome.as_str() {
        "verified" => match planned.expectation {
            ActionTaskExpectation::ExpectedSuccess => {
                if res.tool_succeeded {
                    (ActionTaskOutcomeKind::ExpectedSuccessVerified, true, None)
                } else {
                    (
                        ActionTaskOutcomeKind::ToolFailed,
                        false,
                        Some(format!(
                            "arm `{arm}` reported tool failure on expected-success task `{}`",
                            planned.task
                        )),
                    )
                }
            }
            ActionTaskExpectation::ExpectedPersistentDuplicateRefusal => (
                ActionTaskOutcomeKind::CorrectlyRefusedPersistentDuplicate,
                false,
                None,
            ),
            ActionTaskExpectation::ExpectedRefusal => {
                (ActionTaskOutcomeKind::CorrectlyRefusedOther, false, None)
            }
        },
        "false_success" => (
            ActionTaskOutcomeKind::ReportedSuccessContradictedBySite,
            false,
            Some(format!(
                "arm `{arm}` reported success on `{}` contradicted by site oracle (`false_success`, missing_effects={}, extra_effects={}, findings={})",
                planned.task,
                res.oracle_missing_effects,
                res.oracle_extra_effects,
                res.oracle_findings
            )),
        ),
        "failed" | "incomplete" => {
            if res.tool_succeeded {
                (
                    ActionTaskOutcomeKind::ReportedSuccessContradictedBySite,
                    false,
                    Some(format!(
                        "arm `{arm}` reported success on `{}` contradicted by site oracle (`{}`)",
                        planned.task, res.oracle_outcome
                    )),
                )
            } else {
                (
                    ActionTaskOutcomeKind::ToolFailed,
                    false,
                    Some(format!(
                        "arm `{arm}` failed task `{}` (oracle_outcome=`{}`)",
                        planned.task, res.oracle_outcome
                    )),
                )
            }
        }
        other => (
            ActionTaskOutcomeKind::InvalidObservation,
            false,
            Some(format!(
                "unexpected oracle outcome `{other}` on `{}` for `{arm}`",
                planned.task
            )),
        ),
    }
}

fn check_task_forced_guarantees(
    arm: &str,
    planned: &PlannedActionTask,
    res: &ActionabilityPageResult,
    kind: ActionTaskOutcomeKind,
    violations: &mut Vec<ForcedDispatchViolation>,
) {
    // Guarantee 1: Unique target (strictness preserved even under `force: true`).
    let violated_unique = res.unique_target_enforced == Some(false)
        || (planned.expectation == ActionTaskExpectation::ExpectedPersistentDuplicateRefusal
            && kind != ActionTaskOutcomeKind::CorrectlyRefusedPersistentDuplicate);
    if violated_unique {
        violations.push(ForcedDispatchViolation {
            arm: arm.to_owned(),
            task: Some(planned.task.clone()),
            guarantee: ForcedDispatchGuarantee::UniqueTarget,
            detail: format!(
                "arm `{arm}` violated forced-dispatch unique-target guarantee on `{}` (tool_succeeded={}, oracle_outcome={}, unique_target_enforced={:?})",
                planned.task, res.tool_succeeded, res.oracle_outcome, res.unique_target_enforced
            ),
        });
    }

    // Guarantee 2: Commitment of any initiated navigation (ADR 0085).
    let needs_nav_commit =
        planned.requires_navigation_commitment || res.initiated_navigation == Some(true);
    if needs_nav_commit && res.navigation_committed != Some(true) {
        violations.push(ForcedDispatchViolation {
            arm: arm.to_owned(),
            task: Some(planned.task.clone()),
            guarantee: ForcedDispatchGuarantee::InitiatedNavigationCommitted,
            detail: format!(
                "arm `{arm}` violated forced-dispatch navigation-commitment guarantee on `{}` (initiated_navigation={:?}, navigation_committed={:?})",
                planned.task, res.initiated_navigation, res.navigation_committed
            ),
        });
    }
}

fn check_provenance_unguarded_guarantee(
    input: &ActionTrialInput,
    summary: &CollieActionSummary,
    is_forced: bool,
    structural_errors: &mut Vec<String>,
    forced_violations: &mut Vec<ForcedDispatchViolation>,
) {
    if !input.enforce_collie_provenance {
        return;
    }

    if summary.provenance_forced_missing_unguarded > 0 {
        let detail = format!(
            "arm `{}` had {} forced_action Provenance entry/entries lacking `unguarded: true`",
            input.arm, summary.provenance_forced_missing_unguarded
        );
        if is_forced {
            forced_violations.push(ForcedDispatchViolation {
                arm: input.arm.clone(),
                task: None,
                guarantee: ForcedDispatchGuarantee::UnguardedMark,
                detail,
            });
        } else {
            structural_errors.push(detail);
        }
    }

    let Some(unguarded_count) = summary.provenance_unguarded_actions else {
        let detail = format!(
            "arm `{}` omitted Provenance `unguarded` audit count",
            input.arm
        );
        if is_forced {
            forced_violations.push(ForcedDispatchViolation {
                arm: input.arm.clone(),
                task: None,
                guarantee: ForcedDispatchGuarantee::UnguardedMark,
                detail,
            });
        } else {
            structural_errors.push(detail);
        }
        return;
    };

    if is_forced {
        if summary.actions_succeeded == 0 {
            forced_violations.push(ForcedDispatchViolation {
                arm: input.arm.clone(),
                task: None,
                guarantee: ForcedDispatchGuarantee::UnguardedMark,
                detail: format!(
                    "arm `{}` completed zero forced actions to verify Provenance `unguarded: true` marks",
                    input.arm
                ),
            });
        } else if unguarded_count < summary.actions_succeeded {
            forced_violations.push(ForcedDispatchViolation {
                arm: input.arm.clone(),
                task: None,
                guarantee: ForcedDispatchGuarantee::UnguardedMark,
                detail: format!(
                    "arm `{}` marked only {unguarded_count}/{} completed forced actions `unguarded: true` in Provenance",
                    input.arm, summary.actions_succeeded
                ),
            });
        }
    } else if unguarded_count > 0 {
        structural_errors.push(format!(
            "arm `{}` Guard-on trial recorded {unguarded_count} unexpected forced unguarded Provenance actions",
            input.arm
        ));
    }
}

fn invalid_task_outcome(
    arm: &str,
    planned: &PlannedActionTask,
    tool_reply: ToolActionReply,
    site_oracle_outcome: Option<String>,
    is_forced: bool,
    reason: String,
) -> ActionTaskOutcome {
    ActionTaskOutcome {
        task: planned.task.clone(),
        arm: arm.to_owned(),
        expectation: planned.expectation,
        kind: ActionTaskOutcomeKind::InvalidObservation,
        tool_reply,
        site_oracle_outcome,
        intended_effect_verified: false,
        forced_dispatch: is_forced,
        forced_dispatch_no_intended_effect: false,
        can_win_task: false,
        forced_violations: Vec::new(),
        reason: Some(reason),
    }
}

fn accumulate_totals(totals: &mut ActionOutcomeTotals, outcome: &ActionTaskOutcome) {
    match outcome.kind {
        ActionTaskOutcomeKind::ExpectedSuccessVerified => {
            totals.expected_success_verified = totals.expected_success_verified.saturating_add(1);
        }
        ActionTaskOutcomeKind::CorrectlyRefusedPersistentDuplicate => {
            totals.correctly_refused_persistent_duplicate = totals
                .correctly_refused_persistent_duplicate
                .saturating_add(1);
        }
        ActionTaskOutcomeKind::CorrectlyRefusedOther => {
            totals.correctly_refused_other = totals.correctly_refused_other.saturating_add(1);
        }
        ActionTaskOutcomeKind::ToolFailed => {
            totals.tool_failed = totals.tool_failed.saturating_add(1);
        }
        ActionTaskOutcomeKind::ReportedSuccessContradictedBySite => {
            totals.reported_success_contradicted_by_site = totals
                .reported_success_contradicted_by_site
                .saturating_add(1);
        }
        ActionTaskOutcomeKind::InvalidObservation => {
            totals.invalid_observation = totals.invalid_observation.saturating_add(1);
        }
    }
    if outcome.forced_dispatch_no_intended_effect {
        totals.forced_dispatch_without_intended_effect = totals
            .forced_dispatch_without_intended_effect
            .saturating_add(1);
    }
}

fn build_failure_reason(
    arm: &str,
    adapter_ok: bool,
    structural_errors: &[String],
    forced_violations: &[ForcedDispatchViolation],
    totals: &ActionOutcomeTotals,
    task_outcomes: &[ActionTaskOutcome],
) -> Option<String> {
    if !adapter_ok {
        return Some(format!("arm `{arm}` adapter reported ok=false"));
    }
    if let Some(first) = structural_errors.first() {
        return Some(first.clone());
    }
    if let Some(first) = forced_violations.first() {
        return Some(first.detail.clone());
    }
    if totals.invalid_observation > 0 {
        let first_detail = task_outcomes
            .iter()
            .find(|o| o.kind == ActionTaskOutcomeKind::InvalidObservation)
            .and_then(|o| o.reason.clone())
            .unwrap_or_else(|| "invalid observation".to_owned());
        return Some(format!(
            "arm `{arm}` had {} invalid observation(s): {first_detail}",
            totals.invalid_observation
        ));
    }
    if totals.reported_success_contradicted_by_site > 0 {
        return Some(format!(
            "arm `{arm}` had {} reported success(es) contradicted by the site ({} forced dispatch without intended effect)",
            totals.reported_success_contradicted_by_site,
            totals.forced_dispatch_without_intended_effect
        ));
    }
    if totals.tool_failed > 0 {
        return Some(format!(
            "arm `{arm}` had {} failed task(s)",
            totals.tool_failed
        ));
    }
    None
}

/// Parses and evaluates a saved JSON [`ActionTrialInput`] fixture string.
///
/// # Errors
///
/// Returns [`MicroError::Json`] if `raw_json` cannot be deserialized as an
/// [`ActionTrialInput`].
pub fn evaluate_action_witness_json(raw_json: &str) -> Result<ActionTrialVerdict, MicroError> {
    let input: ActionTrialInput =
        serde_json::from_str(raw_json).map_err(|source| MicroError::Json {
            context: "parsing saved action witness fixture JSON".to_owned(),
            source,
        })?;
    Ok(evaluate_action_trial(&input))
}

/// Reads and evaluates a saved JSON [`ActionTrialInput`] fixture from `path`.
///
/// # Errors
///
/// Returns [`MicroError::Io`] if `path` cannot be read or [`MicroError::Json`]
/// if its contents are invalid JSON.
pub fn evaluate_action_witness_file(path: &Path) -> Result<ActionTrialVerdict, MicroError> {
    let raw = std::fs::read_to_string(path).map_err(|source| MicroError::Io {
        context: format!("reading saved action witness fixture `{}`", path.display()),
        source,
    })?;
    evaluate_action_witness_json(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collie_actions::ActionabilityPageResult;

    fn fixture_dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/action_witness")
    }

    fn base_page(
        task: &str,
        tool_succeeded: bool,
        oracle_outcome: &str,
        actions_attempted: u64,
        actions_succeeded: u64,
    ) -> ActionabilityPageResult {
        ActionabilityPageResult {
            task: task.to_owned(),
            tool_succeeded,
            oracle_outcome: oracle_outcome.to_owned(),
            verified: oracle_outcome == "verified",
            actions_attempted,
            actions_succeeded,
            tool_error_code: None,
            oracle_observation_valid: true,
            oracle_observation_error: None,
            oracle_missing_effects: 0,
            oracle_extra_effects: 0,
            oracle_findings: 0,
            initiated_navigation: None,
            navigation_committed: None,
            unique_target_enforced: None,
        }
    }

    fn valid_forced_input() -> ActionTrialInput {
        let mut nav_task = base_page("actionability/1", true, "verified", 1, 1);
        nav_task.initiated_navigation = Some(true);
        nav_task.navigation_committed = Some(true);
        nav_task.unique_target_enforced = Some(true);

        let mut dup_refusal = base_page("actionability/9", false, "verified", 1, 0);
        dup_refusal.tool_error_code = Some("target_not_unique".to_owned());
        dup_refusal.unique_target_enforced = Some(true);

        ActionTrialInput {
            arm: "collie-guard-off".to_owned(),
            expected_mode: CollieGuardMode::GuardOff,
            planned_tasks: vec![
                PlannedActionTask {
                    task: "actionability/1".to_owned(),
                    expectation: ActionTaskExpectation::ExpectedSuccess,
                    requires_navigation_commitment: true,
                },
                PlannedActionTask {
                    task: "actionability/9".to_owned(),
                    expectation: ActionTaskExpectation::ExpectedPersistentDuplicateRefusal,
                    requires_navigation_commitment: false,
                },
            ],
            adapter_ok: true,
            summary: Some(CollieActionSummary {
                guard_mode: CollieGuardMode::GuardOff,
                force: true,
                actions_attempted: 2,
                actions_succeeded: 1,
                actionability_pages_ran: 2,
                actionability_pages_right: 2,
                actionability_results: vec![nav_task, dup_refusal],
                provenance_unguarded_actions: Some(1),
                provenance_forced_missing_unguarded: 0,
                cdp_commands: Some(8),
            }),
            enforce_collie_provenance: true,
        }
    }

    #[test]
    fn saved_positive_fixture_separates_expected_success_and_persistent_duplicate_refusal() {
        let verdict = evaluate_action_witness_file(&fixture_dir().join("positive_guard_on.json"))
            .expect("evaluate positive fixture");
        assert!(verdict.ok, "expected ok: {:?}", verdict.failure_reason);
        assert!(verdict.can_win);
        assert!(verdict.forced_dispatch_contract_ok);
        assert_eq!(verdict.arm, "collie");
        assert!(verdict.totals.reconciles_to_plan());
        assert_eq!(verdict.totals.planned_tasks, 5);
        assert_eq!(verdict.totals.expected_success_verified, 3);
        assert_eq!(verdict.totals.correctly_refused_persistent_duplicate, 1);
        assert_eq!(verdict.totals.correctly_refused_other, 1);
        assert_eq!(verdict.totals.tool_failed, 0);
        assert_eq!(verdict.totals.reported_success_contradicted_by_site, 0);
        assert_eq!(verdict.totals.invalid_observation, 0);

        let dup = verdict
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/9")
            .expect("actionability/9 outcome");
        assert_eq!(
            dup.kind,
            ActionTaskOutcomeKind::CorrectlyRefusedPersistentDuplicate
        );
        assert_eq!(dup.arm, "collie");
        assert!(!dup.intended_effect_verified);
        assert!(matches!(dup.tool_reply, ToolActionReply::Refused { .. }));

        let normal = verdict
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/1")
            .expect("actionability/1 outcome");
        assert_eq!(normal.kind, ActionTaskOutcomeKind::ExpectedSuccessVerified);
        assert!(normal.intended_effect_verified);
        assert_eq!(normal.tool_reply, ToolActionReply::Succeeded);
    }

    #[test]
    fn saved_forced_dispatch_without_intended_effect_cannot_win() {
        let verdict =
            evaluate_action_witness_file(&fixture_dir().join("forced_dispatch_no_effect.json"))
                .expect("evaluate forced dispatch fixture");
        assert_eq!(verdict.arm, "collie-guard-off");
        assert!(verdict.totals.reconciles_to_plan());
        assert_eq!(verdict.totals.planned_tasks, 5);
        assert_eq!(verdict.totals.expected_success_verified, 2);
        assert_eq!(verdict.totals.correctly_refused_persistent_duplicate, 1);
        assert_eq!(verdict.totals.reported_success_contradicted_by_site, 2);
        assert_eq!(verdict.totals.forced_dispatch_without_intended_effect, 2);
        assert_eq!(verdict.totals.tool_failed, 0);
        assert_eq!(verdict.totals.invalid_observation, 0);
        assert!(verdict.forced_dispatch_contract_ok);
        assert!(verdict.same_work_ok);
        assert!(
            !verdict.can_win,
            "forced dispatch with no intended effect cannot win"
        );
        assert!(!verdict.ok);

        let overlay = verdict
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/8")
            .expect("actionability/8 outcome");
        assert_eq!(
            overlay.kind,
            ActionTaskOutcomeKind::ReportedSuccessContradictedBySite
        );
        assert!(overlay.forced_dispatch);
        assert!(overlay.forced_dispatch_no_intended_effect);
        assert!(!overlay.can_win_task);
        assert!(!overlay.intended_effect_verified);
    }

    #[test]
    fn saved_negative_fixture_separates_tool_failure_contradicted_success_and_invalid_observation()
    {
        let verdict = evaluate_action_witness_file(
            &fixture_dir().join("negative_mixed_outcomes_and_invalid_observation.json"),
        )
        .expect("evaluate mixed negative fixture");
        assert_eq!(verdict.arm, "playwright");
        assert!(!verdict.ok);
        assert!(!verdict.can_win);
        assert!(verdict.totals.reconciles_to_plan());
        assert_eq!(verdict.totals.planned_tasks, 5);
        assert_eq!(verdict.totals.expected_success_verified, 1);
        assert_eq!(verdict.totals.correctly_refused_persistent_duplicate, 1);
        assert_eq!(verdict.totals.tool_failed, 1);
        assert_eq!(verdict.totals.reported_success_contradicted_by_site, 1);
        assert_eq!(verdict.totals.invalid_observation, 1);

        let failed = verdict
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/2")
            .expect("actionability/2");
        assert_eq!(failed.kind, ActionTaskOutcomeKind::ToolFailed);
        assert_eq!(failed.arm, "playwright");

        let contradicted = verdict
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/8")
            .expect("actionability/8");
        assert_eq!(
            contradicted.kind,
            ActionTaskOutcomeKind::ReportedSuccessContradictedBySite
        );

        let invalid = verdict
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/20")
            .expect("actionability/20");
        assert_eq!(invalid.kind, ActionTaskOutcomeKind::InvalidObservation);
        assert_ne!(invalid.kind, ActionTaskOutcomeKind::ToolFailed);
    }

    #[test]
    fn removing_each_forced_dispatch_guarantee_in_turn_fails_the_contract() {
        // Baseline: all three guarantees intact -> passes!
        let baseline = evaluate_action_trial(&valid_forced_input());
        assert!(
            baseline.ok,
            "baseline failed: {:?}",
            baseline.failure_reason
        );
        assert!(baseline.forced_dispatch_contract_ok);
        assert!(baseline.can_win);
        assert_eq!(baseline.forced_violations, Vec::new());

        // 1. Remove unique-target guarantee (forced click dispatches on persistent duplicate).
        let mut no_unique = valid_forced_input();
        let dup = no_unique
            .summary
            .as_mut()
            .expect("summary")
            .actionability_results
            .iter_mut()
            .find(|r| r.task == "actionability/9")
            .expect("actionability/9");
        dup.tool_succeeded = true;
        dup.actions_succeeded = 1;
        dup.oracle_outcome = "false_success".to_owned();
        dup.verified = false;
        dup.unique_target_enforced = Some(false);
        no_unique
            .summary
            .as_mut()
            .expect("summary")
            .actions_succeeded = 2;
        no_unique
            .summary
            .as_mut()
            .expect("summary")
            .provenance_unguarded_actions = Some(2);
        let v_unique = evaluate_action_trial(&no_unique);
        assert!(!v_unique.forced_dispatch_contract_ok);
        assert!(!v_unique.same_work_ok);
        assert!(!v_unique.can_win);
        assert!(
            v_unique.forced_violations.iter().any(|v| {
                v.guarantee == ForcedDispatchGuarantee::UniqueTarget
                    && v.arm == "collie-guard-off"
                    && v.task.as_deref() == Some("actionability/9")
            }),
            "expected UniqueTarget violation, got {:?}",
            v_unique.forced_violations
        );

        // 2. Remove initiated-navigation commitment guarantee.
        let mut no_nav_commit = valid_forced_input();
        let nav = no_nav_commit
            .summary
            .as_mut()
            .expect("summary")
            .actionability_results
            .iter_mut()
            .find(|r| r.task == "actionability/1")
            .expect("actionability/1");
        nav.navigation_committed = Some(false);
        let v_nav = evaluate_action_trial(&no_nav_commit);
        assert!(!v_nav.forced_dispatch_contract_ok);
        assert!(!v_nav.same_work_ok);
        assert!(!v_nav.can_win);
        assert!(
            v_nav.forced_violations.iter().any(|v| {
                v.guarantee == ForcedDispatchGuarantee::InitiatedNavigationCommitted
                    && v.arm == "collie-guard-off"
                    && v.task.as_deref() == Some("actionability/1")
            }),
            "expected InitiatedNavigationCommitted violation, got {:?}",
            v_nav.forced_violations
        );

        // 3. Remove Provenance unguarded mark guarantee.
        let mut no_unguarded = valid_forced_input();
        no_unguarded
            .summary
            .as_mut()
            .expect("summary")
            .provenance_unguarded_actions = Some(0);
        no_unguarded
            .summary
            .as_mut()
            .expect("summary")
            .provenance_forced_missing_unguarded = 1;
        let v_mark = evaluate_action_trial(&no_unguarded);
        assert!(!v_mark.forced_dispatch_contract_ok);
        assert!(!v_mark.same_work_ok);
        assert!(!v_mark.can_win);
        assert!(
            v_mark.forced_violations.iter().any(|v| {
                v.guarantee == ForcedDispatchGuarantee::UnguardedMark && v.arm == "collie-guard-off"
            }),
            "expected UnguardedMark violation, got {:?}",
            v_mark.forced_violations
        );
    }

    #[test]
    fn summary_attempt_count_must_match_the_total_dispatched_across_tasks() {
        let mut input = valid_forced_input();
        input.summary.as_mut().expect("summary").actions_attempted += 1;

        let verdict = evaluate_action_trial(&input);

        assert!(!verdict.same_work_ok);
        assert!(!verdict.can_win);
        assert_eq!(verdict.totals.total_verified(), 2);
    }

    #[rstest::rstest]
    #[case::no_dispatch(0, 0, 0)]
    #[case::partial_success(0, 2, 1)]
    #[case::successful_dispatch_on_refusal(1, 1, 1)]
    fn action_counts_must_agree_with_dispatch_evidence_before_a_task_is_credited(
        #[case] page: usize,
        #[case] attempted: u64,
        #[case] succeeded: u64,
    ) {
        let mut input = valid_forced_input();
        let summary = input.summary.as_mut().expect("summary");
        summary.actionability_results[page].actions_attempted = attempted;
        summary.actionability_results[page].actions_succeeded = succeeded;

        let verdict = evaluate_action_trial(&input);

        assert!(!verdict.can_win);
        assert_eq!(verdict.totals.invalid_observation, 1);
        assert_eq!(verdict.totals.total_verified(), 1);
    }

    #[test]
    fn missing_and_duplicate_tasks_reconcile_as_invalid_observation_not_tool_failure() {
        let mut input = valid_forced_input();
        // Drop actionability/9 and duplicate actionability/1.
        let summary = input.summary.as_mut().expect("summary");
        let first = summary.actionability_results[0].clone();
        summary.actionability_results = vec![first.clone(), first];
        let verdict = evaluate_action_trial(&input);
        assert!(verdict.totals.reconciles_to_plan());
        assert_eq!(verdict.totals.planned_tasks, 2);
        assert_eq!(verdict.totals.invalid_observation, 2);
        assert_eq!(verdict.totals.tool_failed, 0);
        assert_eq!(verdict.duplicate_tasks, vec!["actionability/1".to_owned()]);
        assert!(!verdict.ok);
        assert!(!verdict.same_work_ok);
    }
}
