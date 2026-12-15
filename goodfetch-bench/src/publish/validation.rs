//! Run artifact loading, configuration resolution, redo-disclosure summary,
//! and fail-closed trial/W8/machine validation for benchmark publication
//! (ADRs 0025, 0150; #4456, #4674, #4675, #4787, #4790).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::price_table::{
    ComputePriceTable, DEFAULT_PRICE_TABLE_REL_PATH, load_builtin_price_table,
    load_price_table_from_path,
};
use super::schema::{PublishRequest, RedoDisclosure};
use super::types::{PublishError, is_first_party_arm};
use crate::calibration::{CalibrationConfig, load_builtin_calibrated, load_calibrated_from_path};
use crate::compare::CompetitiveReport;
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::identity::HostIdentity;
use crate::stats::ClaimsManifest;
use crate::trial_schema::{Layer3TrialRecord, RedoInvalidationReason, parse_ndjson};
use crate::types::ProvenanceAudit;
use crate::views::{CellThreePlusOneViews, ComputeRateCard, audit_trials_provenance};

pub(super) fn load_run_artifacts(
    run_dir: &Path,
) -> Result<(CompetitiveReport, Vec<Layer3TrialRecord>), PublishError> {
    let report_path = run_dir.join("report.json");
    if !report_path.is_file() {
        return Err(PublishError::MissingRunArtifact {
            path: report_path,
            reason: "report.json is absent (run incomplete or same-work check failed)".to_owned(),
        });
    }
    let report_text = std::fs::read_to_string(&report_path).map_err(|source| PublishError::Io {
        path: report_path.clone(),
        source,
    })?;
    let report: CompetitiveReport =
        serde_json::from_str(&report_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", report_path.display()),
        })?;

    let ndjson_path = run_dir.join("trials.ndjson");
    let json_path = run_dir.join("trials.json");
    let (trials_path, raw_bytes) = if ndjson_path.is_file() {
        let bytes = std::fs::read(&ndjson_path).map_err(|source| PublishError::Io {
            path: ndjson_path.clone(),
            source,
        })?;
        (ndjson_path, bytes)
    } else if json_path.is_file() {
        let bytes = std::fs::read(&json_path).map_err(|source| PublishError::Io {
            path: json_path.clone(),
            source,
        })?;
        (json_path, bytes)
    } else {
        return Err(PublishError::MissingRunArtifact {
            path: ndjson_path,
            reason: "expected `trials.ndjson` or `trials.json` in run folder".to_owned(),
        });
    };

    let raw_text = String::from_utf8(raw_bytes).map_err(|err| PublishError::InvalidRunData {
        reason: format!(
            "trials file `{}` is not valid UTF-8: {err}",
            trials_path.display()
        ),
    })?;
    let trials: Vec<Layer3TrialRecord> = if trials_path.extension().is_some_and(|ext| ext == "json")
    {
        serde_json::from_str(&raw_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", trials_path.display()),
        })?
    } else {
        parse_ndjson(&raw_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", trials_path.display()),
        })?
    };

    Ok((report, trials))
}

pub(super) fn require_publish_calibration(
    req: &PublishRequest,
) -> Result<CalibrationConfig, PublishError> {
    if let Some(path) = req.calibration_config.as_deref() {
        return Ok(load_calibrated_from_path(path)?);
    }
    let run_cal = req.run_dir.join("calibration.toml");
    if run_cal.is_file() {
        return Ok(load_calibrated_from_path(&run_cal)?);
    }
    let repo_cal = req.repo_root.join("goodfetch-bench/calibration.toml");
    if repo_cal.is_file() {
        return Ok(load_calibrated_from_path(&repo_cal)?);
    }
    Ok(load_builtin_calibrated()?)
}

pub(super) fn resolve_publish_price_table(
    req: &PublishRequest,
    report: &CompetitiveReport,
) -> Result<ComputePriceTable, PublishError> {
    if let Some(path) = req.price_table_path.as_deref() {
        return load_price_table_from_path(path);
    }
    let run_price_table = req.run_dir.join("price-table.toml");
    if run_price_table.is_file() {
        return load_price_table_from_path(&run_price_table);
    }
    if report.rate_card != ComputeRateCard::default_public() {
        return Ok(ComputePriceTable::from_rate_card(&report.rate_card));
    }
    let repo_price_table = req.repo_root.join(DEFAULT_PRICE_TABLE_REL_PATH);
    if repo_price_table.is_file() {
        return load_price_table_from_path(&repo_price_table);
    }
    load_builtin_price_table()
}

pub(super) fn resolve_claims_manifest(
    req: &PublishRequest,
    report: &CompetitiveReport,
) -> Result<ClaimsManifest, PublishError> {
    if let Some(manifest) = &req.claims_manifest {
        return Ok(manifest.clone());
    }
    if let Some(path) = req.claims_manifest_path.as_deref() {
        let raw = std::fs::read_to_string(path).map_err(|source| PublishError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        return serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", path.display()),
        });
    }
    let manifest_path = req.run_dir.join("claims-manifest.json");
    if manifest_path.is_file() {
        let raw = std::fs::read_to_string(&manifest_path).map_err(|source| PublishError::Io {
            path: manifest_path.clone(),
            source,
        })?;
        return serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", manifest_path.display()),
        });
    }
    if let Some(manifest) = &report.claims_manifest {
        return Ok(manifest.clone());
    }
    Err(PublishError::MissingClaimsManifest {
        reason: format!(
            "no predeclared claims manifest found (checked PublishRequest::claims_manifest, `{}` and report.claims_manifest); publication never infers the plan from whichever tools returned",
            manifest_path.display()
        ),
    })
}

type RedoBlockScope<'a> = (
    &'a str,
    &'a str,
    &'a str,
    LifecycleKind,
    &'a str,
    Option<u64>,
    CompileAxis,
    GuaranteeAxis,
    Option<&'a str>,
    u32,
    u32,
);

fn redo_scope(rec: &Layer3TrialRecord) -> RedoBlockScope<'_> {
    (
        rec.key.campaign.as_str(),
        rec.family.as_str(),
        rec.key.host_id.as_str(),
        rec.lifecycle,
        rec.key.workload_digest.as_str(),
        rec.key.workload_size,
        rec.key.compile_axis,
        rec.key.guarantee_axis,
        rec.key.settings_profile.as_deref(),
        rec.key.concurrency,
        rec.key.block,
    )
}

pub(super) fn summarize_redo_disclosure(
    trials: &[Layer3TrialRecord],
) -> Result<RedoDisclosure, PublishError> {
    let mut archived_reasons: BTreeMap<(RedoBlockScope<'_>, u32), RedoInvalidationReason> =
        BTreeMap::new();
    let mut redo_events: BTreeMap<(RedoBlockScope<'_>, u32), RedoInvalidationReason> =
        BTreeMap::new();
    let mut archived_trials = 0usize;
    let mut total_redo_trials = 0usize;
    let mut max_redo_generation = 0u32;

    for rec in trials {
        if rec.redo_generation > 0 && rec.redo_reason.is_none() {
            return Err(PublishError::InvalidRunData {
                reason: format!(
                    "trial `{}` has redo_generation={} without a typed redo_reason",
                    rec.key.attempt_id, rec.redo_generation
                ),
            });
        }
        if rec.archived {
            archived_trials += 1;
            if let Some(reason) = rec.redo_reason {
                archived_reasons.insert((redo_scope(rec), rec.redo_generation), reason);
            }
        }
        if rec.redo_generation > 0 {
            total_redo_trials += 1;
            max_redo_generation = max_redo_generation.max(rec.redo_generation);
            if let Some(reason) = rec.redo_reason {
                redo_events
                    .entry((redo_scope(rec), rec.redo_generation))
                    .or_insert(reason);
            }
        }
    }

    let mut reasons: BTreeMap<RedoInvalidationReason, usize> = BTreeMap::new();
    for (&(scope, gen_num), &fallback_reason) in &redo_events {
        // When a block is redone multiple times, `apply_interleaved_redo` records
        // each transition `g -> g+1` on the archived generation `g` block; prefer
        // that archived transition reason when present so chained redos preserve
        // every distinct invalidation reason accurately.
        let reason = gen_num
            .checked_sub(1)
            .and_then(|prev_gen| archived_reasons.get(&(scope, prev_gen)).copied())
            .unwrap_or(fallback_reason);
        *reasons.entry(reason).or_insert(0) += 1;
    }

    Ok(RedoDisclosure {
        total_redo_blocks: redo_events.len(),
        total_redo_trials,
        archived_trials,
        max_redo_generation,
        reasons,
    })
}

pub(super) fn validate_report_and_trials(
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
    recomputed_views: &[CellThreePlusOneViews],
    min_blocks: usize,
) -> Result<ProvenanceAudit, PublishError> {
    if !report.publishable || !report.host.is_publishable() {
        return Err(PublishError::NotPublishable {
            reason: format!(
                "execution_class=`{}`, report.publishable={}, host.is_publishable={}",
                report.execution_class.label(),
                report.publishable,
                report.host.is_publishable()
            ),
        });
    }

    validate_named_machine(&report.host)?;

    let active_trials: Vec<&Layer3TrialRecord> = trials
        .iter()
        .filter(|t| t.is_active() && !t.is_descriptive_site_ledger())
        .collect();
    if active_trials.is_empty() {
        return Err(PublishError::InsufficientTrials {
            cell: "all".to_owned(),
            found_blocks: 0,
            required_blocks: min_blocks,
        });
    }

    if recomputed_views.is_empty() {
        return Err(PublishError::FailedSameWork {
            reason: "recomputed views contain zero cells".to_owned(),
        });
    }

    for trial in trials {
        validate_w8_trial_wording_for_publish(trial)?;
    }

    let trial_blocks_by_cell = validate_active_trials(&active_trials)?;
    validate_view_cells(recomputed_views, &trial_blocks_by_cell, min_blocks)?;

    let provenance_audit = audit_trials_provenance(trials, report.execution_class);
    if !provenance_audit.claim_eligible {
        let reasons: Vec<String> = provenance_audit
            .violations
            .iter()
            .map(|v| format!("[{}] {}", v.kind.label(), v.message))
            .collect();
        return Err(PublishError::InvalidProvenance {
            reason: reasons.join("; "),
        });
    }
    Ok(provenance_audit)
}

type CellBlockKey<'a> = (
    &'a str,
    LifecycleKind,
    &'a str,
    Option<u64>,
    CompileAxis,
    GuaranteeAxis,
    Option<&'a str>,
    Option<&'a str>,
    u32,
    &'a str,
);

pub(super) fn validate_active_trials<'a>(
    active_trials: &[&'a Layer3TrialRecord],
) -> Result<BTreeMap<CellBlockKey<'a>, BTreeSet<u32>>, PublishError> {
    let mut trial_blocks_by_cell: BTreeMap<CellBlockKey<'a>, BTreeSet<u32>> = BTreeMap::new();
    for trial in active_trials {
        if !trial.invalidation.is_valid() {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "trial `{}` ({}/{}) is invalidated: {}",
                    trial.key.attempt_id,
                    trial.family,
                    trial.key.arm,
                    trial.invalidation.label()
                ),
            });
        }
        let first_party = is_first_party_arm(&trial.key.arm);
        if let Some(verdict) = trial.action_witness.as_ref() {
            if verdict.totals.invalid_observation > 0 || !verdict.totals.reconciles_to_plan() {
                return Err(PublishError::FailedSameWork {
                    reason: format!(
                        "trial `{}` ({}/{}) recorded invalid action witness observation(s) (invalid={}, accounted {}/{})",
                        trial.key.attempt_id,
                        trial.family,
                        trial.key.arm,
                        verdict.totals.invalid_observation,
                        verdict.totals.accounted_tasks(),
                        verdict.totals.planned_tasks
                    ),
                });
            }
            if first_party
                && (!verdict.forced_dispatch_contract_ok
                    || verdict.totals.reported_success_contradicted_by_site > 0
                    || verdict.totals.tool_failed > 0)
            {
                return Err(PublishError::FailedSameWork {
                    reason: format!(
                        "first-party trial `{}` ({}/{}) failed action witness verification (forced_dispatch_ok={}, contradicted={}, tool_failed={})",
                        trial.key.attempt_id,
                        trial.family,
                        trial.key.arm,
                        verdict.forced_dispatch_contract_ok,
                        verdict.totals.reported_success_contradicted_by_site,
                        verdict.totals.tool_failed
                    ),
                });
            }
        }
        let w8_rung2_inconclusive_publishable = validate_w8_trial_for_publish(trial, first_party)?;
        if first_party
            && ((!trial.oracle_ok && !w8_rung2_inconclusive_publishable)
                || trial.false_success_count > 0
                || !trial.witness_eligibility.is_eligible()
                || trial.surviving_children > 0)
        {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "first-party trial `{}` ({}/{}) failed product correctness verification (oracle_ok={}, false_success={}, witness_eligible={}, surviving_children={})",
                    trial.key.attempt_id,
                    trial.family,
                    trial.key.arm,
                    trial.oracle_ok,
                    trial.false_success_count,
                    trial.witness_eligibility.is_eligible(),
                    trial.surviving_children
                ),
            });
        }
        // Trials with `!trial.same_work_ok` (while host/network/oracle invalidation is
        // still `Valid` and first-party oracle/correctness checks pass) flow into
        // unconditional completion-rate (with Wilson 95% CI) and Lachin ordinal
        // worst-rank Standing views (#4731); rival-only failures become ineligible
        // without aborting publication (#4791).
        trial_blocks_by_cell
            .entry((
                trial.family.as_str(),
                trial.lifecycle,
                trial.key.workload_digest.as_str(),
                trial.key.workload_size,
                trial.key.compile_axis,
                trial.key.guarantee_axis,
                trial.key.settings_profile.as_deref(),
                trial.key.allocator.as_deref(),
                trial.key.concurrency,
                trial.key.arm.as_str(),
            ))
            .or_default()
            .insert(trial.key.block);
    }
    Ok(trial_blocks_by_cell)
}

fn validate_w8_trial_wording_for_publish(trial: &Layer3TrialRecord) -> Result<(), PublishError> {
    let context = format!(
        "{} ({}/{})",
        trial.key.attempt_id, trial.family, trial.key.arm
    );
    if let Some(w8) = trial.antibot_w8.as_ref() {
        if let Some(violation) = crate::antibot_w8::validate_w8_trial_wording(
            w8,
            trial.failed_reason.as_deref(),
            &context,
        )
        .into_iter()
        .next()
        {
            return Err(PublishError::Adr0150WordingViolation {
                family: violation.family,
                matched: violation.matched,
                location: violation.location,
            });
        }
    } else if crate::antibot_w8::is_w8_scenario(&trial.family)
        && let Some(reason) = trial.failed_reason.as_deref()
        && let Some(violation) =
            crate::antibot_w8::validate_adr0150_wording(reason, &format!("{context}:failed_reason"))
                .into_iter()
                .next()
    {
        return Err(PublishError::Adr0150WordingViolation {
            family: violation.family,
            matched: violation.matched,
            location: violation.location,
        });
    }
    Ok(())
}

fn validate_w8_trial_for_publish(
    trial: &Layer3TrialRecord,
    first_party: bool,
) -> Result<bool, PublishError> {
    validate_w8_trial_wording_for_publish(trial)?;
    let Some(w8) = trial.antibot_w8.as_ref() else {
        return Ok(false);
    };
    let w8_invariants_ok = !trial.timed_out
        && w8.rung1_verified == w8.rung1_total
        && w8.tasks_inconclusive == w8.rung2_inconclusive
        && w8.tasks_refuted == 0
        && trial.same_work_ok
        && trial.false_success_count == 0
        && trial.witness_eligibility.is_eligible()
        && trial.surviving_children == 0;
    // Enforce W8 invariants unconditionally on every first-party W8 trial AND
    // on any W8 trial claiming `oracle_ok = true`, so timed-out trials, partial
    // Rung 1 verification, or refuted W8 tasks can never slip past publication.
    if (first_party || trial.oracle_ok) && !w8_invariants_ok {
        return Err(PublishError::FailedSameWork {
            reason: format!(
                "W8 trial `{}` ({}/{}) failed W8 publish verification (timed_out={}, oracle_ok={}, same_work_ok={}, rung1={}/{}, tasks_refuted={}, tasks_inconclusive={}, rung2_inconclusive={}, false_success={}, surviving_children={})",
                trial.key.attempt_id,
                trial.family,
                trial.key.arm,
                trial.timed_out,
                trial.oracle_ok,
                trial.same_work_ok,
                w8.rung1_verified,
                w8.rung1_total,
                w8.tasks_refuted,
                w8.tasks_inconclusive,
                w8.rung2_inconclusive,
                trial.false_success_count,
                trial.surviving_children
            ),
        });
    }
    Ok(w8_invariants_ok && w8.rung2_inconclusive > 0)
}

fn validate_view_cells(
    views: &[CellThreePlusOneViews],
    trial_blocks_by_cell: &BTreeMap<CellBlockKey<'_>, BTreeSet<u32>>,
    min_blocks: usize,
) -> Result<(), PublishError> {
    for cell in views {
        if !cell.invalidation.is_valid() {
            return Err(PublishError::FailedSameWork {
                reason: format!(
                    "cell `{}/{}` is invalidated: {}",
                    cell.family,
                    cell.arm,
                    cell.invalidation.label()
                ),
            });
        }
        let cell_label = format!(
            "{}/{}/{}/{}/c{}",
            cell.family,
            cell.arm,
            cell.compile_axis.label(),
            cell.guarantee_axis.label(),
            cell.concurrency
        );
        if cell.blocks_total < min_blocks {
            return Err(PublishError::InsufficientTrials {
                cell: cell_label,
                found_blocks: cell.blocks_total,
                required_blocks: min_blocks,
            });
        }
        let observed_blocks = trial_blocks_by_cell
            .get(&(
                cell.family.as_str(),
                cell.lifecycle,
                cell.workload_digest.as_str(),
                cell.workload_size,
                cell.compile_axis,
                cell.guarantee_axis,
                cell.settings_profile.as_deref(),
                cell.allocator.as_deref(),
                cell.concurrency,
                cell.arm.as_str(),
            ))
            .map_or(0, BTreeSet::len);
        if observed_blocks < min_blocks {
            return Err(PublishError::InsufficientTrials {
                cell: cell_label,
                found_blocks: observed_blocks,
                required_blocks: min_blocks,
            });
        }
    }
    Ok(())
}

fn validate_named_machine(host: &HostIdentity) -> Result<(), PublishError> {
    let missing = host.missing_named_machine_fields();
    if !missing.is_empty() {
        return Err(PublishError::UnnamedMachine {
            missing_fields: missing,
        });
    }
    Ok(())
}
