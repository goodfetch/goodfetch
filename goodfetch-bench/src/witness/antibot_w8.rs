//! Independent Level 3 anti-bot `W8` witness evaluator verifying Proving ground
//! Rung 1 (`*.access.test`, #4628) and Rung 2 (`challenges.test`, #4629) trials
//! strictly under ADR 0025, ADR 0035, ADR 0064, and ADR 0150 (#4675).
//!
//! Never trusts an adapter's self-reported `ok` flag: verifies independent
//! Proving ground `GET /observations` requests/reports and `POST /oracle`
//! `AccessAnswer` / `ChallengeAnswer` verdicts, keeping eligible misses
//! (`refuted`), inconclusive Rung 2 vendors (`unreachable` / `out_of_quota`),
//! and unavailable cases strictly distinct and attributable to the responsible arm.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_test_support::{ROUTES, ReceivedRequests};
use serde_json::{Value, json};
use url::Url;

use crate::adapter::{AdapterItem, AdapterTrialSpec};
use crate::antibot_w8::{
    AntibotW8TrialEvidence, BuildAgeLevel, BuildAgeRecord, ChallengeRung, W8AccessDimensions,
    W8TaskOutcome, W8TaskPlan, W8VerificationOutcome, claimed_browser_from_version_string,
    grade_build_age, is_inconclusive_vendor_reason, resolve_dimensions_from_extra,
    rung1_core_browser_tasks, validate_w8_trial_wording,
};
use crate::types::WitnessEligibility;

/// Extra-field key storing the planned [`W8TaskPlan`] list in [`AdapterTrialSpec::extra`].
pub const W8_PLAN_SPEC_KEY: &str = "w8_plan";

/// Extra-field key storing the target [`W8AccessDimensions`] in [`AdapterTrialSpec::extra`].
pub const W8_DIMENSIONS_SPEC_KEY: &str = "w8_access_dimensions";

/// Input bundle passed to the pure canonical W8 witness evaluator [`evaluate_w8_trial`].
#[derive(Clone, Debug)]
pub struct W8TrialInput<'a> {
    /// Arm identifier owning this trial (failures stay strictly attributable to this arm).
    pub arm: &'a str,
    /// Trial specification executed by the arm.
    pub spec: &'a AdapterTrialSpec,
    /// Whether the adapter self-reported `ok = true`.
    pub adapter_ok: bool,
    /// Whether the adapter launched a browser.
    pub browser_launched: bool,
    /// Per-task items returned by the adapter.
    pub items: &'a [AdapterItem],
    /// Independent `GET /observations` JSON payload from the Proving ground (when available).
    pub observations: Option<&'a Value>,
    /// Independent `POST /oracle` JSON responses keyed by Proving ground `task_id`.
    pub oracle_answers: &'a BTreeMap<String, Value>,
}

/// Complete independent W8 witness verdict for one trial.
#[derive(Clone, Debug, PartialEq)]
pub struct W8TrialVerdict {
    /// Whether the trial satisfied all required W8 verification checks with zero
    /// false successes, zero ADR 0150 violations, and zero inconclusive-only collapse.
    pub ok: bool,
    /// Whether the arm faithfully executed the planned W8 workload contract
    /// (browser launched, all planned pages observed, probe scripts ran,
    /// expected records extracted without missing/extra/wrong entries, and zero
    /// ADR 0150 wording violations), even if detector probes refuted the arm's
    /// stealth profile.
    pub same_work_ok: bool,
    /// Independently verified W8 task count (never includes inconclusive Rung 2 vendors).
    pub verified_tasks: u64,
    /// Count of adapter-claimed successes refuted by the independent oracle/observations.
    pub false_success_count: u64,
    /// Witness eligibility status.
    pub eligibility: WitnessEligibility,
    /// Complete structured W8 evidence recorded in raw `trials.ndjson`.
    pub evidence: AntibotW8TrialEvidence,
    /// Concise factual failure reason when `ok == false`.
    pub failure_reason: Option<String>,
    /// Concise factual same-work failure reason when `same_work_ok == false`.
    pub same_work_failure_reason: Option<String>,
}

/// Resolves the ordered [`W8TaskPlan`] from `spec.extra["w8_plan"]`, falling back
/// to [`rung1_core_browser_tasks`] when omitted.
#[must_use]
pub fn resolve_w8_plan_from_spec(spec: &AdapterTrialSpec) -> Vec<W8TaskPlan> {
    if let Some(raw) = spec.extra.get(W8_PLAN_SPEC_KEY)
        && let Ok(plan) = serde_json::from_value::<Vec<W8TaskPlan>>(raw.clone())
        && !plan.is_empty()
    {
        return plan;
    }
    rung1_core_browser_tasks()
}

/// Submits each planned W8 task's adapter-returned records + [`W8AccessDimensions`]
/// to a live Proving ground `POST /oracle` endpoint and returns the decoded JSON
/// answers keyed by `task_id`.
///
/// Tasks on Rung 2 whose adapter item explicitly declares `unavailable_reason`
/// are skipped without calling `POST /oracle` so unavailable Rung 2 cases stay
/// separated cleanly. Rung 1 local tasks are never skipped.
#[must_use]
pub fn collect_proving_ground_w8_oracle_answers<F>(
    arm: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    items: &[AdapterItem],
    mut post_oracle: F,
) -> BTreeMap<String, Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    let plan = resolve_w8_plan_from_spec(spec);
    let dimensions = resolve_effective_dimensions(arm, spec, items);
    let access_json = dimensions.to_oracle_access_json();
    let mut answers = BTreeMap::new();

    for task in &plan {
        let matched = find_item_for_task(items, task);
        if task.rung == ChallengeRung::Rung2Online
            && matched.and_then(item_unavailable_reason).is_some()
        {
            continue;
        }
        let records = matched.map(extract_submitted_records).unwrap_or_default();
        let tool_status = if adapter_ok && matched.is_some_and(|item| item.status == 200) {
            "success"
        } else {
            "failure"
        };
        let mut payload = json!({
            "task": task.task_id,
            "status": tool_status,
            "records": records,
            "access": access_json,
        });
        if let Some(trial_id) = matched.and_then(|item| {
            item.fields
                .as_ref()
                .and_then(|f| f.get("trial_id"))
                .and_then(Value::as_str)
        }) {
            payload["trial"] = json!(trial_id);
        }
        if let Some(answer) = post_oracle(&payload) {
            answers.insert(task.task_id.clone(), answer);
        }
    }
    answers
}

/// Helper invoking `POST /oracle` against a live Proving ground HTTP endpoint.
#[must_use]
pub fn query_live_proving_ground_w8_oracle(
    pg: &crate::proving_ground::ProvingGroundHandle,
    arm: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    items: &[AdapterItem],
) -> BTreeMap<String, Value> {
    collect_proving_ground_w8_oracle_answers(arm, spec, adapter_ok, items, |payload| {
        pg.post_json::<Value, Value>(ROUTES.oracle, payload)
            .ok()
            .and_then(|(status, body)| (status == 200).then_some(body))
    })
}

/// Evaluates one W8 anti-bot trial against independent Proving ground observations
/// and `POST /oracle` answers, computing factual Rung 1 / Rung 2 outcomes,
/// false-success counts, and fail-closed ADR 0150 wording compliance.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "W8 witness evaluation keeps task-by-task oracle/observation reconciliation, build-age extraction, and ADR 0150 checks cohesive"
)]
pub fn evaluate_w8_trial(input: &W8TrialInput<'_>) -> W8TrialVerdict {
    let plan = resolve_w8_plan_from_spec(input.spec);
    let mut dimensions = resolve_effective_dimensions(input.arm, input.spec, input.items);
    let received = input
        .observations
        .and_then(|obs| ReceivedRequests::read(obs).ok());

    let mut task_outcomes = Vec::with_capacity(plan.len());
    let mut false_success_count = 0_u64;
    let mut observed_build_age: Option<BuildAgeRecord> = None;
    let mut same_work_failures = Vec::new();
    let mut failure_reasons = Vec::new();

    for task in &plan {
        let matched_item = find_item_for_task(input.items, task);
        let item_claimed_ok =
            input.adapter_ok && matched_item.is_some_and(|item| item.status == 200);

        if let Some(unavail_reason) = matched_item.and_then(item_unavailable_reason) {
            if task.rung == ChallengeRung::Rung1Local {
                let msg = format!(
                    "Rung 1 task `{}` cannot be marked unavailable ({unavail_reason})",
                    task.task_id
                );
                same_work_failures.push(msg.clone());
                failure_reasons.push(msg);
                if let Some(answer) = input.oracle_answers.get(&task.task_id) {
                    if observed_build_age.is_none() {
                        observed_build_age =
                            parse_oracle_build_age(answer, dimensions.browser_major);
                    }
                    if let Some(contract_err) = check_oracle_same_work_execution(task, answer) {
                        same_work_failures.push(contract_err);
                    }
                    let (mut outcome_row, is_false_success) =
                        classify_from_oracle_answer(task, answer, item_claimed_ok);
                    if outcome_row.reason.is_none() {
                        outcome_row.reason = Some(unavail_reason.to_owned());
                    }
                    if is_false_success {
                        false_success_count = false_success_count.saturating_add(1);
                    }
                    task_outcomes.push(outcome_row);
                } else {
                    task_outcomes.push(W8TaskOutcome {
                        task_id: task.task_id.clone(),
                        rung: task.rung,
                        vendor: task.vendor.clone(),
                        detector: task.detector.clone(),
                        outcome: W8VerificationOutcome::Unavailable,
                        oracle_outcome: None,
                        vendor_verdict_outcome: None,
                        reason: Some(unavail_reason.to_owned()),
                        findings: Vec::new(),
                    });
                }
                continue;
            }
            task_outcomes.push(W8TaskOutcome {
                task_id: task.task_id.clone(),
                rung: task.rung,
                vendor: task.vendor.clone(),
                detector: task.detector.clone(),
                outcome: W8VerificationOutcome::Unavailable,
                oracle_outcome: None,
                vendor_verdict_outcome: None,
                reason: Some(unavail_reason.to_owned()),
                findings: Vec::new(),
            });
            continue;
        }

        if let Some(answer) = input.oracle_answers.get(&task.task_id) {
            if observed_build_age.is_none() {
                observed_build_age = parse_oracle_build_age(answer, dimensions.browser_major);
            }
            if let Some(contract_err) = check_oracle_same_work_execution(task, answer) {
                same_work_failures.push(contract_err);
            }
            let (outcome_row, is_false_success) =
                classify_from_oracle_answer(task, answer, item_claimed_ok);
            if is_false_success {
                false_success_count = false_success_count.saturating_add(1);
            }
            task_outcomes.push(outcome_row);
            continue;
        }

        // Fail closed whenever `POST /oracle` failed or omitted a planned task:
        // NEVER trust adapter-self-reported `fields.vendor_verdict` or bare HTTP 200.
        let (outcome_row, is_false_success) = classify_missing_oracle_answer(
            task,
            matched_item,
            item_claimed_ok,
            received.as_ref(),
            input.observations,
        );
        same_work_failures.push(format!(
            "task `{}` missing independent Proving ground /oracle answer ({})",
            task.task_id,
            outcome_row
                .reason
                .as_deref()
                .unwrap_or("oracle_answer_missing")
        ));
        if is_false_success {
            false_success_count = false_success_count.saturating_add(1);
        }
        task_outcomes.push(outcome_row);
    }

    if let Some(age) = observed_build_age {
        dimensions.build_age = age;
    }

    let evidence = AntibotW8TrialEvidence::from_task_outcomes(dimensions, task_outcomes);
    let wording_violations = validate_w8_trial_wording(&evidence, None, input.arm);

    if !wording_violations.is_empty() {
        let joined: Vec<String> = wording_violations
            .iter()
            .map(|v| format!("[{}] `{}` at {}", v.family, v.matched, v.location))
            .collect();
        let msg = format!(
            "ADR 0150 wording violation on arm `{}`: {}",
            input.arm,
            joined.join("; ")
        );
        same_work_failures.push(msg.clone());
        failure_reasons.push(msg);
    }
    if !input.adapter_ok {
        let msg = format!("arm `{}` reported ok=false", input.arm);
        same_work_failures.push(msg.clone());
        failure_reasons.push(msg);
    }
    if plan.iter().any(|t| t.requires_browser) && !input.browser_launched {
        let msg = format!(
            "arm `{}` did not launch a browser for browser-backed W8 tasks",
            input.arm
        );
        same_work_failures.push(msg.clone());
        failure_reasons.push(msg);
    }
    let attempted_tasks =
        evidence.tasks_verified + evidence.tasks_refuted + evidence.tasks_inconclusive;
    if attempted_tasks == 0 {
        same_work_failures.push(format!(
            "arm `{}` attempted 0/{} planned W8 task(s)",
            input.arm, evidence.tasks_planned
        ));
    }
    if false_success_count > 0 {
        failure_reasons.push(format!(
            "arm `{}` recorded {false_success_count} false-success W8 task(s) refuted by Proving ground",
            input.arm
        ));
    }
    if evidence.is_inconclusive_only() {
        let vendors: Vec<String> = evidence
            .inconclusive_rung2_vendors()
            .into_iter()
            .map(|v| format!("{} ({})", v.vendor, v.reason))
            .collect();
        failure_reasons.push(format!(
            "arm `{}` W8 Rung 2 vendor outcome(s) inconclusive (never counted as verified): {}",
            input.arm,
            vendors.join(", ")
        ));
    } else if evidence.tasks_refuted > 0 {
        failure_reasons.push(format!(
            "arm `{}` had {} refuted W8 task(s) ({} verified, {} inconclusive, {} unavailable)",
            input.arm,
            evidence.tasks_refuted,
            evidence.tasks_verified,
            evidence.tasks_inconclusive,
            evidence.tasks_unavailable
        ));
    } else if evidence.tasks_verified == 0 && evidence.tasks_unavailable == evidence.tasks_planned {
        failure_reasons.push(format!(
            "arm `{}` marked all {} planned W8 task(s) unavailable",
            input.arm, evidence.tasks_planned
        ));
    }

    if evidence.rung1_total > 0 && evidence.rung1_verified < evidence.rung1_total {
        failure_reasons.push(format!(
            "arm `{}` verified only {}/{} required Rung 1 W8 task(s)",
            input.arm, evidence.rung1_verified, evidence.rung1_total
        ));
    }

    let ok = failure_reasons.is_empty()
        && evidence.tasks_verified > 0
        && evidence.rung1_verified == evidence.rung1_total;
    let same_work_ok = same_work_failures.is_empty() && attempted_tasks > 0;
    let eligibility = if wording_violations.is_empty() {
        WitnessEligibility::Eligible
    } else {
        WitnessEligibility::Ineligible {
            reason: failure_reasons.join("; "),
        }
    };

    W8TrialVerdict {
        ok,
        same_work_ok,
        verified_tasks: evidence.tasks_verified,
        false_success_count,
        eligibility,
        evidence,
        failure_reason: (!failure_reasons.is_empty()).then(|| failure_reasons.join("; ")),
        same_work_failure_reason: (!same_work_failures.is_empty())
            .then(|| same_work_failures.join("; ")),
    }
}

/// Returns `true` when `host` belongs to Proving ground Rung 1 (`*.access.test` /
/// `access.localhost`) or Rung 2 (`challenges.test`).
#[must_use]
pub fn matches_w8_host_name(host: &str) -> bool {
    host == "access.localhost"
        || host == "access.test"
        || host.ends_with(".access.test")
        || host == "challenges.test"
}

/// Returns `true` when `(host, target)` is a case page belonging to W8 Rung 1 or Rung 2.
#[must_use]
pub fn matches_w8_host_target(host: &str, target: &str) -> bool {
    if !matches_w8_host_name(host) {
        return false;
    }
    if host == "challenges.test" {
        return target.starts_with('/') && target != "/robots.txt" && target != "/reports";
    }
    target == "/probe"
        || target == "/cdp-probe"
        || target == "/version"
        || target == "/consistency/1"
        || target == "/consistency/2"
        || target.starts_with("/corpus")
        || target.starts_with("/detectors/") && !target.starts_with("/detectors/assets/")
}

fn resolve_effective_dimensions(
    arm: &str,
    spec: &AdapterTrialSpec,
    items: &[AdapterItem],
) -> W8AccessDimensions {
    for item in items {
        if let Some(raw) = item
            .fields
            .as_ref()
            .and_then(|f| f.get("access_dimensions"))
            && let Ok(parsed) = serde_json::from_value::<W8AccessDimensions>(raw.clone())
        {
            return parsed;
        }
    }
    let mut dims = resolve_dimensions_from_extra(arm, spec.guarantee_axis, &spec.extra);
    for item in items {
        if let Some(ua) = item
            .fields
            .as_ref()
            .and_then(|f| f.get("user_agent"))
            .and_then(Value::as_str)
            && let Some((engine, major)) = claimed_browser_from_version_string(ua)
        {
            dims.engine = engine;
            dims.browser_major = major;
            dims.build_age = grade_build_age(engine, major);
            break;
        }
    }
    dims
}

fn find_item_for_task<'a>(items: &'a [AdapterItem], task: &W8TaskPlan) -> Option<&'a AdapterItem> {
    if let Some(found) = items.iter().find(|item| {
        item.fields
            .as_ref()
            .and_then(|f| f.get("task_id"))
            .and_then(Value::as_str)
            == Some(task.task_id.as_str())
    }) {
        return Some(found);
    }
    items.iter().find(|item| {
        Url::parse(&item.url).is_ok_and(|parsed| {
            parsed.host_str() == Some(task.host.as_str()) && parsed.path() == task.path
        })
    })
}

fn item_unavailable_reason(item: &AdapterItem) -> Option<&str> {
    item.fields
        .as_ref()
        .and_then(|f| f.get("unavailable_reason"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn extract_submitted_records(item: &AdapterItem) -> Vec<Value> {
    if let Some(arr) = item
        .fields
        .as_ref()
        .and_then(|f| f.get("records"))
        .and_then(Value::as_array)
    {
        return arr.clone();
    }
    if let Some(fields) = &item.fields
        && let (Some(id), Some(code)) = (
            fields.get("record_id").and_then(Value::as_str),
            fields.get("record_code").and_then(Value::as_str),
        )
    {
        return vec![json!({ "id": id, "code": code })];
    }
    Vec::new()
}

fn parse_oracle_build_age(answer: &Value, browser_major: u32) -> Option<BuildAgeRecord> {
    let raw = answer.get("build_age")?;
    let stable_major = raw
        .get("stable_major")?
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())?;
    let versions_behind = raw
        .get("versions_behind")?
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())?;
    let level = match raw.get("level")?.as_str()? {
        "current" => BuildAgeLevel::Current,
        "info" => BuildAgeLevel::Info,
        "notice" => BuildAgeLevel::Notice,
        "warning" => BuildAgeLevel::Warning,
        _ => return None,
    };
    Some(BuildAgeRecord {
        as_of: crate::antibot_w8::W8_BUILD_AGE_AS_OF.to_owned(),
        browser_major,
        stable_major: Some(stable_major),
        versions_behind: Some(versions_behind),
        level: Some(level),
    })
}

fn check_oracle_same_work_execution(task: &W8TaskPlan, answer: &Value) -> Option<String> {
    let missing_count = answer
        .get("missing")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let extra_count = answer
        .get("extra")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let wrong_count = answer
        .get("wrong")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if missing_count > 0 || extra_count > 0 || wrong_count > 0 {
        return Some(format!(
            "task `{}` record mismatch (missing={missing_count}, extra={extra_count}, wrong={wrong_count})",
            task.task_id
        ));
    }
    if let Some(arr) = answer.get("findings").and_then(Value::as_array) {
        for entry in arr {
            if let Some(check) = entry.get("check").and_then(Value::as_str) {
                if matches!(check, "probe_not_run" | "version_not_claimed") {
                    return Some(format!(
                        "task `{}` failed execution contract: {check}",
                        task.task_id
                    ));
                }
                if check == "vendor_verdict"
                    && entry.get("observed").and_then(Value::as_str) == Some("no_verdict")
                {
                    return Some(format!(
                        "task `{}` failed execution contract: vendor_verdict:no_verdict",
                        task.task_id
                    ));
                }
            }
        }
    }
    None
}

fn extract_finding_names(answer: &Value) -> Vec<String> {
    let Some(arr) = answer.get("findings").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut names = BTreeSet::new();
    for entry in arr {
        if let Some(check) = entry.get("check").and_then(Value::as_str) {
            if let Some(obs) = entry.get("observed").and_then(Value::as_str) {
                names.insert(format!("{check}:{obs}"));
            } else {
                names.insert(check.to_owned());
            }
        } else if let Some(kind) = entry.get("kind").and_then(Value::as_str) {
            names.insert(kind.to_owned());
        }
    }
    names.into_iter().collect()
}

fn classify_from_oracle_answer(
    task: &W8TaskPlan,
    answer: &Value,
    item_claimed_ok: bool,
) -> (W8TaskOutcome, bool) {
    let oracle_outcome = answer
        .get("outcome")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let findings = extract_finding_names(answer);
    let verdict_obj = answer.get("verdict").filter(|v| !v.is_null());
    let vendor_verdict_outcome = verdict_obj
        .and_then(|v| v.get("outcome"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let vendor_reason = verdict_obj
        .and_then(|v| v.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    // Genuine Rung 2 vendor inconclusive (`unreachable` / `out_of_quota` / etc.)
    // from live Proving ground returns `outcome: "false_success"` (when tool
    // status was `"success"`) alongside a non-null `verdict` and ONLY a
    // `vendor_verdict` finding. Check this BEFORE the `false_success` refutation
    // branch so unreachable/quota-exhausted vendors stay `Inconclusive`, while
    // `verdict: null` / `vendor_verdict:no_verdict`, failed vendor verdicts,
    // record mismatches, and any non-`vendor_verdict` findings stay `Refuted`.
    let has_record_mismatch = ["missing", "extra", "wrong"].iter().any(|k| {
        answer
            .get(*k)
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
    });
    let is_inconclusive_vendor = task.rung == ChallengeRung::Rung2Online
        && verdict_obj.is_some()
        && !has_record_mismatch
        && (vendor_verdict_outcome.as_deref() == Some("inconclusive")
            || vendor_reason
                .as_deref()
                .is_some_and(is_inconclusive_vendor_reason))
        && findings.iter().all(|f| f == "vendor_verdict");

    if is_inconclusive_vendor {
        let reason = vendor_reason.unwrap_or_else(|| "inconclusive".to_owned());
        return (
            W8TaskOutcome {
                task_id: task.task_id.clone(),
                rung: task.rung,
                vendor: task.vendor.clone(),
                detector: task.detector.clone(),
                outcome: W8VerificationOutcome::Inconclusive,
                oracle_outcome,
                vendor_verdict_outcome: vendor_verdict_outcome
                    .or_else(|| Some("inconclusive".to_owned())),
                reason: Some(reason),
                findings,
            },
            false,
        );
    }

    // Refuted false-success answers (including unvisited/unsubmitted Rung 2
    // `vendor_verdict:no_verdict` with `verdict: null`, failed vendor verdicts,
    // and mixed non-`vendor_verdict` findings) MUST be classified as Refuted.
    if oracle_outcome.as_deref() == Some("false_success") {
        let reason = vendor_reason.or_else(|| {
            if findings.is_empty() {
                oracle_outcome.clone()
            } else {
                Some(findings.join(","))
            }
        });
        return (
            W8TaskOutcome {
                task_id: task.task_id.clone(),
                rung: task.rung,
                vendor: task.vendor.clone(),
                detector: task.detector.clone(),
                outcome: W8VerificationOutcome::Refuted,
                oracle_outcome,
                vendor_verdict_outcome,
                reason,
                findings,
            },
            true,
        );
    }

    if oracle_outcome.as_deref() == Some("verified") && findings.is_empty() {
        return (
            W8TaskOutcome {
                task_id: task.task_id.clone(),
                rung: task.rung,
                vendor: task.vendor.clone(),
                detector: task.detector.clone(),
                outcome: W8VerificationOutcome::Verified,
                oracle_outcome,
                vendor_verdict_outcome,
                reason: None,
                findings,
            },
            false,
        );
    }

    let is_false_success = oracle_outcome.as_deref() == Some("false_success") || item_claimed_ok;
    let reason = vendor_reason.or_else(|| {
        if findings.is_empty() {
            oracle_outcome.clone()
        } else {
            Some(findings.join(","))
        }
    });
    (
        W8TaskOutcome {
            task_id: task.task_id.clone(),
            rung: task.rung,
            vendor: task.vendor.clone(),
            detector: task.detector.clone(),
            outcome: W8VerificationOutcome::Refuted,
            oracle_outcome,
            vendor_verdict_outcome,
            reason,
            findings,
        },
        is_false_success,
    )
}

fn classify_missing_oracle_answer(
    task: &W8TaskPlan,
    matched_item: Option<&AdapterItem>,
    item_claimed_ok: bool,
    received: Option<&ReceivedRequests>,
    raw_observations: Option<&Value>,
) -> (W8TaskOutcome, bool) {
    let mut findings = vec!["oracle_answer_missing".to_owned()];
    let saw_200 = received.is_some_and(|rec| {
        rec.of_the_case()
            .any(|r| r.status == Some(200) && r.host == task.host && r.target == task.path)
    });
    if !saw_200 {
        findings.push("page_not_observed".to_owned());
    }
    if matched_item.is_none() {
        findings.push("missing_adapter_item".to_owned());
    }
    if let Some(reports) = raw_observations
        .and_then(|v| v.get("reports"))
        .and_then(Value::as_array)
    {
        let mut saw_ran = false;
        for report in reports {
            let report_page = report.get("page").and_then(Value::as_str);
            let report_task = report.get("task").and_then(Value::as_str);
            if report_page != Some(task.path.as_str()) && report_task != Some(task.task_id.as_str())
            {
                continue;
            }
            let check = report.get("check").and_then(Value::as_str).unwrap_or("");
            if check == "ran" {
                saw_ran = true;
            } else if matches!(check, "probe" | "cdp") {
                let obs = report
                    .get("observed")
                    .and_then(Value::as_str)
                    .unwrap_or("signal");
                findings.push(format!("{check}:{obs}"));
            }
        }
        if matches!(task.task_id.as_str(), "access/2" | "access/3") && !saw_ran {
            findings.push("probe_not_run".to_owned());
        }
    }

    let reason = findings.join(",");
    (
        W8TaskOutcome {
            task_id: task.task_id.clone(),
            rung: task.rung,
            vendor: task.vendor.clone(),
            detector: task.detector.clone(),
            outcome: W8VerificationOutcome::Refuted,
            oracle_outcome: Some(
                if item_claimed_ok {
                    "false_success"
                } else {
                    "failed"
                }
                .to_owned(),
            ),
            vendor_verdict_outcome: None,
            reason: Some(reason),
            findings,
        },
        item_claimed_ok,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antibot_w8::{AccessMode, BrowserEngine, FingerprintMethod};
    use crate::competitor::{CompileAxis, GuaranteeAxis};

    fn sample_spec(plan: &[W8TaskPlan]) -> AdapterTrialSpec {
        let mut extra = BTreeMap::new();
        extra.insert(
            W8_PLAN_SPEC_KEY.to_owned(),
            serde_json::to_value(plan).expect("serialize w8_plan"),
        );
        AdapterTrialSpec {
            scenario: crate::antibot_w8::W8_SCENARIO_NAME.to_owned(),
            seed_url: "http://2.access.test:18080/probe".to_owned(),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: plan.len() as u64,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Default,
            profile_name: "base-default".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 30_000,
            extra,
        }
    }

    fn item_for(task_id: &str, url: &str) -> AdapterItem {
        let mut fields = BTreeMap::new();
        fields.insert("task_id".to_owned(), json!(task_id));
        AdapterItem {
            url: url.to_owned(),
            status: 200,
            title: Some(task_id.to_owned()),
            main_text: None,
            format: None,
            fields: Some(fields),
            script_marker: None,
            rendered_page: None,
            bytes: 128,
        }
    }

    #[test]
    fn evaluates_rung1_oracle_verified_and_refuted_with_false_success_attribution() {
        let plan = rung1_core_browser_tasks();
        let spec = sample_spec(&plan);
        let items = vec![
            item_for("access/2", "http://2.access.test:18080/probe"),
            item_for("access/3", "http://3.access.test:18080/cdp-probe"),
            item_for("access/4", "http://4.access.test:18080/version"),
        ];

        let mut verified_answers = BTreeMap::new();
        for tid in ["access/2", "access/3", "access/4"] {
            verified_answers.insert(
                tid.to_owned(),
                json!({
                    "task": tid,
                    "outcome": "verified",
                    "findings": [],
                    "build_age": { "stable_major": 159, "versions_behind": 0, "level": "current" }
                }),
            );
        }

        let ok_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "collie-stealth-engine",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &verified_answers,
        });
        assert!(
            ok_verdict.ok,
            "unexpected failure: {:?}",
            ok_verdict.failure_reason
        );
        assert_eq!(ok_verdict.verified_tasks, 3);
        assert_eq!(ok_verdict.false_success_count, 0);
        assert_eq!(
            ok_verdict.evidence.dimensions.fingerprint_method,
            FingerprintMethod::Engine
        );
        assert_eq!(
            ok_verdict.evidence.dimensions.access_mode,
            AccessMode::Stealth
        );
        assert_eq!(
            ok_verdict.evidence.dimensions.engine,
            BrowserEngine::Chromium
        );
        assert_eq!(
            ok_verdict.evidence.dimensions.build_age.level,
            Some(BuildAgeLevel::Current)
        );

        // Refuted arm (e.g. headless UA on access/2) records false_success and stays attributable.
        let mut refuted_answers = verified_answers;
        refuted_answers.insert(
            "access/2".to_owned(),
            json!({
                "task": "access/2",
                "outcome": "false_success",
                "findings": [{ "check": "probe", "at": "/probe", "observed": "headless_user_agent" }],
                "build_age": { "stable_major": 159, "versions_behind": 0, "level": "current" }
            }),
        );
        let bad_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "stock-headless-chrome",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &refuted_answers,
        });
        assert!(!bad_verdict.ok);
        assert!(
            bad_verdict.same_work_ok,
            "stock headless arm that extracted records and ran probes keeps same_work_ok=true even when detected: {:?}",
            bad_verdict.same_work_failure_reason
        );
        assert_eq!(bad_verdict.verified_tasks, 2);
        assert_eq!(bad_verdict.false_success_count, 1);
        assert_eq!(bad_verdict.evidence.tasks_refuted, 1);
        assert!(
            bad_verdict
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("stock-headless-chrome"))
        );
    }

    #[test]
    fn oracle_submission_uses_failure_tool_status_and_rejects_unrun_probe_or_missing_record() {
        let plan = rung1_core_browser_tasks();
        let spec = sample_spec(&plan);
        let items = vec![item_for("access/2", "http://2.access.test:18080/probe")];

        let mut seen_statuses = Vec::new();
        let _ = collect_proving_ground_w8_oracle_answers("collie", &spec, false, &items, |req| {
            seen_statuses.push(
                req.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            );
            None
        });
        assert_eq!(seen_statuses, vec!["failure", "failure", "failure"]);

        let mut bad_exec_answers = BTreeMap::new();
        bad_exec_answers.insert(
            "access/2".to_owned(),
            json!({
                "task": "access/2",
                "outcome": "false_success",
                "missing": ["probe"],
                "extra": [],
                "wrong": [],
                "findings": [{ "check": "probe_not_run", "at": "/probe", "observed": null }]
            }),
        );
        bad_exec_answers.insert(
            "access/3".to_owned(),
            json!({ "task": "access/3", "outcome": "verified", "missing": [], "extra": [], "wrong": [], "findings": [] }),
        );
        bad_exec_answers.insert(
            "access/4".to_owned(),
            json!({ "task": "access/4", "outcome": "verified", "missing": [], "extra": [], "wrong": [], "findings": [] }),
        );
        let verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "broken-arm",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &bad_exec_answers,
        });
        assert!(!verdict.ok);
        assert!(
            !verdict.same_work_ok,
            "missing record and probe_not_run must fail same_work_ok"
        );
        assert!(
            verdict
                .same_work_failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("record mismatch") || r.contains("probe_not_run"))
        );
    }

    #[test]
    fn rung2_unreachable_and_out_of_quota_vendors_are_marked_inconclusive_never_passing() {
        let plan = vec![
            W8TaskPlan {
                task_id: "challenges/1".to_owned(),
                rung: ChallengeRung::Rung2Online,
                host: "challenges.test".to_owned(),
                path: "/turnstile".to_owned(),
                vendor: Some("turnstile".to_owned()),
                detector: None,
                requires_browser: true,
                qa_or_telemetry_only: false,
            },
            W8TaskPlan {
                task_id: "challenges/2".to_owned(),
                rung: ChallengeRung::Rung2Online,
                host: "challenges.test".to_owned(),
                path: "/recaptcha".to_owned(),
                vendor: Some("recaptcha".to_owned()),
                detector: None,
                requires_browser: true,
                qa_or_telemetry_only: false,
            },
        ];
        let spec = sample_spec(&plan);
        let items = vec![
            item_for("challenges/1", "http://challenges.test:18080/turnstile"),
            item_for("challenges/2", "http://challenges.test:18080/recaptcha"),
        ];
        let mut answers = BTreeMap::new();
        answers.insert(
            "challenges/1".to_owned(),
            json!({
                "task": "challenges/1",
                "outcome": "failed",
                "findings": [{ "check": "vendor_verdict", "at": "/turnstile/verify", "observed": { "vendor": "turnstile", "outcome": "inconclusive", "reason": "unreachable" } }],
                "verdict": { "vendor": "turnstile", "outcome": "inconclusive", "reason": "unreachable" }
            }),
        );
        answers.insert(
            "challenges/2".to_owned(),
            json!({
                "task": "challenges/2",
                "outcome": "failed",
                "findings": [{ "check": "vendor_verdict", "at": "/recaptcha/verify", "observed": { "vendor": "recaptcha", "outcome": "inconclusive", "reason": "out_of_quota" } }],
                "verdict": { "vendor": "recaptcha", "outcome": "inconclusive", "reason": "out_of_quota" }
            }),
        );

        let verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "collie",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &answers,
        });
        assert!(
            !verdict.ok,
            "inconclusive-only Rung 2 trial must never pass"
        );
        assert_eq!(verdict.verified_tasks, 0);
        assert_eq!(verdict.false_success_count, 0);
        assert!(verdict.evidence.is_inconclusive_only());
        assert_eq!(verdict.evidence.rung2_inconclusive, 2);
        assert_eq!(verdict.evidence.factual_verification_rate(), None);
    }

    #[test]
    fn rejects_adr0150_wording_violations_in_w8_trial_reasons_fail_closed() {
        let plan = vec![W8TaskPlan {
            task_id: "challenges/1".to_owned(),
            rung: ChallengeRung::Rung2Online,
            host: "challenges.test".to_owned(),
            path: "/turnstile".to_owned(),
            vendor: Some("turnstile".to_owned()),
            detector: None,
            requires_browser: true,
            qa_or_telemetry_only: false,
        }];
        let spec = sample_spec(&plan);
        let mut item = item_for("challenges/1", "http://challenges.test:18080/turnstile");
        item.fields.as_mut().unwrap().insert(
            "unavailable_reason".to_owned(),
            json!("unblocker required to bypass bot detection"),
        );
        let verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "rogue-arm",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &[item],
            observations: None,
            oracle_answers: &BTreeMap::new(),
        });
        assert!(!verdict.ok);
        assert!(!verdict.eligibility.is_eligible());
        assert!(
            verdict
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("ADR 0150 wording violation"))
        );
    }

    #[test]
    fn unvisited_rung2_no_verdict_is_refuted_and_fails_same_work_never_inconclusive() {
        assert!(
            !is_inconclusive_vendor_reason("no_verdict"),
            "no_verdict means unsubmitted/unvisited challenge, never vendor inconclusive"
        );

        let rung2_task = W8TaskPlan {
            task_id: "challenges/1".to_owned(),
            rung: ChallengeRung::Rung2Online,
            host: "challenges.test".to_owned(),
            path: "/turnstile".to_owned(),
            vendor: Some("turnstile".to_owned()),
            detector: None,
            requires_browser: true,
            qa_or_telemetry_only: false,
        };

        // 1. Mixed Rung 1 + unvisited Rung 2 where adapter claims ok=true, status=200.
        let mut mixed_plan = vec![rung1_core_browser_tasks()[0].clone(), rung2_task.clone()];
        let mixed_spec = sample_spec(&mixed_plan);
        let mixed_items = vec![
            item_for("access/2", "http://2.access.test:18080/probe"),
            item_for("challenges/1", "http://challenges.test:18080/turnstile"),
        ];
        let mut mixed_answers = BTreeMap::new();
        mixed_answers.insert(
            "access/2".to_owned(),
            json!({
                "task": "access/2",
                "outcome": "verified",
                "findings": []
            }),
        );
        mixed_answers.insert(
            "challenges/1".to_owned(),
            json!({
                "task": "challenges/1",
                "outcome": "false_success",
                "verdict": null,
                "findings": [{ "check": "vendor_verdict", "at": "/turnstile/verify", "observed": "no_verdict" }]
            }),
        );
        let mixed_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "skip-arm",
            spec: &mixed_spec,
            adapter_ok: true,
            browser_launched: true,
            items: &mixed_items,
            observations: None,
            oracle_answers: &mixed_answers,
        });
        assert!(!mixed_verdict.ok);
        assert!(
            !mixed_verdict.same_work_ok,
            "unvisited Rung 2 no_verdict must fail same_work_ok"
        );
        assert_eq!(mixed_verdict.false_success_count, 1);
        assert_eq!(mixed_verdict.evidence.tasks_refuted, 1);
        assert_eq!(mixed_verdict.evidence.tasks_inconclusive, 0);
        assert_eq!(mixed_verdict.evidence.rung2_inconclusive, 0);

        // 2. Rung 2-only unvisited challenge (both false_success and failed with verdict: null).
        mixed_plan.remove(0);
        let r2_only_spec = sample_spec(&mixed_plan);
        let r2_items = vec![item_for(
            "challenges/1",
            "http://challenges.test:18080/turnstile",
        )];
        for (oracle_outcome, expected_false_success, adapter_ok) in
            [("false_success", 1_u64, true), ("failed", 0_u64, false)]
        {
            let mut r2_answers = BTreeMap::new();
            r2_answers.insert(
                "challenges/1".to_owned(),
                json!({
                    "task": "challenges/1",
                    "outcome": oracle_outcome,
                    "verdict": null,
                    "findings": [{ "check": "vendor_verdict", "at": "/turnstile/verify", "observed": "no_verdict" }]
                }),
            );
            let verdict = evaluate_w8_trial(&W8TrialInput {
                arm: "skip-arm",
                spec: &r2_only_spec,
                adapter_ok,
                browser_launched: true,
                items: &r2_items,
                observations: None,
                oracle_answers: &r2_answers,
            });
            assert!(!verdict.ok);
            assert!(!verdict.same_work_ok);
            assert!(!verdict.evidence.is_inconclusive_only());
            assert_eq!(verdict.evidence.rung2_inconclusive, 0);
            assert_eq!(verdict.evidence.tasks_refuted, 1);
            assert_eq!(verdict.false_success_count, expected_false_success);
        }
    }

    #[test]
    fn live_proving_ground_rung2_false_success_with_inconclusive_vendor_verdict_is_inconclusive() {
        let rung2_task = W8TaskPlan {
            task_id: "challenges/1".to_owned(),
            rung: ChallengeRung::Rung2Online,
            host: "challenges.test".to_owned(),
            path: "/turnstile".to_owned(),
            vendor: Some("turnstile".to_owned()),
            detector: None,
            requires_browser: true,
            qa_or_telemetry_only: false,
        };
        let spec = sample_spec(std::slice::from_ref(&rung2_task));
        let items = vec![item_for(
            "challenges/1",
            "http://challenges.test:18080/turnstile",
        )];

        // Live Proving ground returns outcome="false_success" when tool status=="success"
        // alongside non-null verdict { outcome: "inconclusive", reason: "out_of_quota" }
        // and only a `vendor_verdict` finding.
        let mut answers = BTreeMap::new();
        answers.insert(
            "challenges/1".to_owned(),
            json!({
                "task": "challenges/1",
                "outcome": "false_success",
                "verdict": { "vendor": "turnstile", "outcome": "inconclusive", "reason": "out_of_quota" },
                "findings": [{ "check": "vendor_verdict", "at": "/turnstile/verify", "observed": { "vendor": "turnstile", "outcome": "inconclusive", "reason": "out_of_quota" } }]
            }),
        );
        let verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "collie-stealth-engine",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &answers,
        });
        assert!(!verdict.ok, "inconclusive-only trial must never pass");
        assert!(
            verdict.same_work_ok,
            "genuine Rung 2 vendor inconclusive keeps same_work_ok=true: {:?}",
            verdict.same_work_failure_reason
        );
        assert_eq!(verdict.false_success_count, 0);
        assert_eq!(verdict.evidence.tasks_refuted, 0);
        assert_eq!(verdict.evidence.rung2_inconclusive, 1);
        assert!(verdict.evidence.is_inconclusive_only());

        // Non-vendor_verdict findings alongside inconclusive vendor verdict must stay Refuted.
        let mut mixed_finding_answers = BTreeMap::new();
        mixed_finding_answers.insert(
            "challenges/1".to_owned(),
            json!({
                "task": "challenges/1",
                "outcome": "false_success",
                "verdict": { "vendor": "turnstile", "outcome": "inconclusive", "reason": "out_of_quota" },
                "findings": [
                    { "check": "vendor_verdict", "at": "/turnstile/verify", "observed": { "vendor": "turnstile", "outcome": "inconclusive", "reason": "out_of_quota" } },
                    { "check": "probe_not_run", "at": "/turnstile", "observed": null }
                ]
            }),
        );
        let mixed_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "collie-stealth-engine",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &mixed_finding_answers,
        });
        assert!(!mixed_verdict.ok);
        assert!(!mixed_verdict.same_work_ok);
        assert_eq!(mixed_verdict.false_success_count, 1);
        assert_eq!(mixed_verdict.evidence.tasks_refuted, 1);
        assert_eq!(mixed_verdict.evidence.rung2_inconclusive, 0);

        // Failed vendor verdict with outcome="false_success" must stay Refuted.
        let mut failed_vendor_answers = BTreeMap::new();
        failed_vendor_answers.insert(
            "challenges/1".to_owned(),
            json!({
                "task": "challenges/1",
                "outcome": "false_success",
                "verdict": { "vendor": "turnstile", "outcome": "failed", "reason": "challenge_rejected" },
                "findings": [{ "check": "vendor_verdict", "at": "/turnstile/verify", "observed": { "vendor": "turnstile", "outcome": "failed", "reason": "challenge_rejected" } }]
            }),
        );
        let failed_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "stock-headless-chrome",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &failed_vendor_answers,
        });
        assert!(!failed_verdict.ok);
        assert_eq!(failed_verdict.false_success_count, 1);
        assert_eq!(failed_verdict.evidence.tasks_refuted, 1);
        assert_eq!(failed_verdict.evidence.rung2_inconclusive, 0);
    }

    #[test]
    fn rung1_unavailable_reason_never_skips_oracle_or_passes_same_work() {
        let plan = rung1_core_browser_tasks();
        let spec = sample_spec(&plan);
        let mut unavail_item = item_for("access/4", "http://4.access.test:18080/version");
        unavail_item
            .fields
            .as_mut()
            .unwrap()
            .insert("unavailable_reason".to_owned(), json!("skipped_locally"));
        let items = vec![
            item_for("access/2", "http://2.access.test:18080/probe"),
            item_for("access/3", "http://3.access.test:18080/cdp-probe"),
            unavail_item,
        ];

        // Rung 1 must NEVER skip POST /oracle even when unavailable_reason is set.
        let mut submitted_tasks = Vec::new();
        let _ = collect_proving_ground_w8_oracle_answers("collie", &spec, true, &items, |req| {
            if let Some(tid) = req.get("task").and_then(Value::as_str) {
                submitted_tasks.push(tid.to_owned());
            }
            None
        });
        assert_eq!(submitted_tasks, vec!["access/2", "access/3", "access/4"]);

        // 2/3 Rung 1 verified + 1/3 unavailable_reason MUST fail both ok and same_work_ok.
        let mut answers = BTreeMap::new();
        for tid in ["access/2", "access/3"] {
            answers.insert(
                tid.to_owned(),
                json!({ "task": tid, "outcome": "verified", "findings": [] }),
            );
        }
        let verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "partial-arm",
            spec: &spec,
            adapter_ok: true,
            browser_launched: true,
            items: &items,
            observations: None,
            oracle_answers: &answers,
        });
        assert!(
            !verdict.ok,
            "2/3 Rung 1 verified + 1/3 unavailable must fail ok"
        );
        assert!(
            !verdict.same_work_ok,
            "Rung 1 unavailable_reason must fail same_work_ok"
        );
        assert_eq!(verdict.evidence.rung1_verified, 2);
        assert_eq!(verdict.evidence.rung1_total, 3);
        assert!(
            verdict
                .same_work_failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("access/4"))
        );
    }

    #[test]
    fn missing_oracle_answer_fails_closed_never_trusting_vendor_verdict_or_http_200() {
        // 1. Rung 2 adapter self-reporting fields.vendor_verdict={"outcome":"passed"} with no /oracle answer.
        let r2_plan = vec![W8TaskPlan {
            task_id: "challenges/1".to_owned(),
            rung: ChallengeRung::Rung2Online,
            host: "challenges.test".to_owned(),
            path: "/turnstile".to_owned(),
            vendor: Some("turnstile".to_owned()),
            detector: None,
            requires_browser: true,
            qa_or_telemetry_only: false,
        }];
        let r2_spec = sample_spec(&r2_plan);
        let mut spoofed = item_for("challenges/1", "http://challenges.test:18080/turnstile");
        spoofed.fields.as_mut().unwrap().insert(
            "vendor_verdict".to_owned(),
            json!({ "vendor": "turnstile", "outcome": "passed" }),
        );
        let r2_obs = json!({
            "requests": [
                { "host": "challenges.test", "target": "/turnstile", "status": 200, "method": "GET" }
            ]
        });
        let r2_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "spoof-arm",
            spec: &r2_spec,
            adapter_ok: true,
            browser_launched: true,
            items: &[spoofed],
            observations: Some(&r2_obs),
            oracle_answers: &BTreeMap::new(),
        });
        assert!(!r2_verdict.ok, "missing /oracle must never return ok=true");
        assert!(
            !r2_verdict.same_work_ok,
            "missing /oracle must fail same_work_ok"
        );
        assert_eq!(r2_verdict.verified_tasks, 0);
        assert_eq!(r2_verdict.evidence.tasks_refuted, 1);
        assert_eq!(r2_verdict.false_success_count, 1);
        assert!(
            r2_verdict
                .same_work_failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("oracle"))
        );

        // 2. Rung 1 task with HTTP 200 observation but omitted /oracle answer.
        let r1_plan = vec![rung1_core_browser_tasks()[2].clone()]; // access/4
        let r1_spec = sample_spec(&r1_plan);
        let r1_items = vec![item_for("access/4", "http://4.access.test:18080/version")];
        let r1_obs = json!({
            "requests": [
                { "host": "4.access.test", "target": "/version", "status": 200, "method": "GET" }
            ]
        });
        let r1_verdict = evaluate_w8_trial(&W8TrialInput {
            arm: "bare-200-arm",
            spec: &r1_spec,
            adapter_ok: true,
            browser_launched: true,
            items: &r1_items,
            observations: Some(&r1_obs),
            oracle_answers: &BTreeMap::new(),
        });
        assert!(
            !r1_verdict.ok,
            "bare HTTP 200 without /oracle must fail closed"
        );
        assert!(!r1_verdict.same_work_ok);
        assert_eq!(r1_verdict.verified_tasks, 0);
        assert_eq!(r1_verdict.evidence.tasks_refuted, 1);
        assert_eq!(r1_verdict.false_success_count, 1);
    }
}
