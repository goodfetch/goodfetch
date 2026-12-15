//! Published row assembly, claim-to-standing matching, trial summary
//! filtering, and dependent multi-arm best-rival conclusions (ADR 0025;
//! #4674, #4787, #4791).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::review::HoldStatus;
use super::schema::{
    BestRivalConclusion, ClaimDirection, DependentConclusionStatus, PublishedCellRow,
    PublishedClaim, PublishedStandingRow, PublishedTrialSummary,
};
use super::types::{PublishError, is_first_party_arm, product_display_name};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::stats::{PrimaryMetric, StandingComparison, wilson_ci95};
use crate::trial_schema::Layer3TrialRecord;
use crate::types::{ExcludedRecoveryTool, Metric};
use crate::views::{CellThreePlusOneViews, FeasibilityStatus};

pub(super) fn collect_products_reached(
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
) -> Vec<String> {
    let mut products = BTreeSet::new();
    for cell in views {
        if let Some(name) =
            product_display_name(&cell.product).or_else(|| product_display_name(&cell.arm))
        {
            products.insert(name.to_owned());
        }
    }
    for standing in standings {
        if let Some(name) = product_display_name(&standing.candidate_arm) {
            products.insert(name.to_owned());
        }
    }
    products.into_iter().collect()
}

pub(super) fn build_published_cells(
    views: &[CellThreePlusOneViews],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> Vec<PublishedCellRow> {
    views
        .iter()
        .map(|cell| {
            let hold_status = arm_holds
                .get(&cell.arm)
                .copied()
                .unwrap_or(HoldStatus::Published);
            let product = product_display_name(&cell.product)
                .or_else(|| product_display_name(&cell.arm))
                .map_or_else(|| cell.product.clone(), str::to_owned);
            PublishedCellRow {
                campaign: cell.campaign.clone(),
                host_hard_hash: cell.host_hard_hash.clone(),
                family: cell.family.clone(),
                product,
                lifecycle: cell.lifecycle,
                workload_digest: cell.workload_digest.clone(),
                workload_size: cell.workload_size,
                compile_axis: cell.compile_axis,
                guarantee_axis: cell.guarantee_axis,
                settings_profile: cell.settings_profile.clone(),
                allocator: cell.allocator.clone(),
                concurrency: cell.concurrency,
                arm: cell.arm.clone(),
                hold_status,
                hold_label: hold_status.display_label(),
                views: (!hold_status.is_held()).then(|| cell.clone()),
                completion_ci95: (!hold_status.is_held())
                    .then(|| wilson_ci95(cell.blocks_completed, cell.blocks_total))
                    .flatten(),
            }
        })
        .collect()
}

pub(super) fn build_published_standings(
    standings: &[StandingComparison],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> Vec<PublishedStandingRow> {
    standings
        .iter()
        .map(|st| {
            let hold_status = arm_holds
                .get(&st.rival_arm)
                .copied()
                .unwrap_or(HoldStatus::Published);
            let product = product_display_name(&st.candidate_arm)
                .unwrap_or(&st.candidate_arm)
                .to_owned();
            PublishedStandingRow {
                product,
                family: st.family.clone(),
                lifecycle: st.lifecycle,
                workload_digest: st.workload_digest.clone(),
                workload_size: st.workload_size,
                compile_axis: st.compile_axis,
                guarantee_axis: st.guarantee_axis,
                settings_profile: st.settings_profile.clone(),
                host_hard_hash: st.host_hard_hash.clone(),
                concurrency: st.concurrency,
                candidate_arm: st.candidate_arm.clone(),
                rival_arm: st.rival_arm.clone(),
                candidate_allocator: st.candidate_allocator.clone(),
                rival_allocator: st.rival_allocator.clone(),
                candidate_build: st.candidate_build.clone(),
                rival_build: st.rival_build.clone(),
                hold_status,
                hold_label: hold_status.display_label(),
                standing: (!hold_status.is_held()).then(|| st.clone()),
                ordinal_worst_rank_applied: (!hold_status.is_held()).then_some(
                    st.candidate_blocks_ok < st.blocks_total
                        || st.rival_blocks_ok < st.blocks_total,
                ),
            }
        })
        .collect()
}

fn published_claim_matches_standing(claim: &PublishedClaim, st: &StandingComparison) -> bool {
    let product = product_display_name(&st.candidate_arm).unwrap_or(&st.candidate_arm);
    let arm_ok = claim.candidate_arm.is_empty() || claim.candidate_arm == st.candidate_arm;
    let concurrency_ok = claim.concurrency == 0 || claim.concurrency == st.concurrency;
    let id_ok = st
        .claim_id
        .as_deref()
        .is_none_or(|st_id| claim.id.is_empty() || claim.id == st_id);
    st.family == claim.family
        && st.rival_arm == claim.comparator
        && st.primary_metric == claim.metric
        && product == claim.product
        && arm_ok
        && st.compile_axis == claim.compile_axis
        && st.guarantee_axis == claim.guarantee_axis
        && concurrency_ok
        && claim.lifecycle.is_none_or(|lc| st.lifecycle == lc)
        && claim
            .workload_digest
            .as_deref()
            .is_none_or(|d| st.workload_digest == d)
        && claim
            .workload_size
            .is_none_or(|sz| st.workload_size == Some(sz))
        && claim
            .settings_profile
            .as_deref()
            .is_none_or(|sp| st.settings_profile.as_deref() == Some(sp))
        && claim
            .host_hard_hash
            .as_deref()
            .is_none_or(|h| st.host_hard_hash == h)
        && claim
            .candidate_allocator
            .as_deref()
            .is_none_or(|a| st.candidate_allocator.as_deref() == Some(a))
        && claim
            .rival_allocator
            .as_deref()
            .is_none_or(|a| st.rival_allocator.as_deref() == Some(a))
        && claim
            .candidate_build
            .as_deref()
            .is_none_or(|b| st.candidate_build.as_deref() == Some(b))
        && claim
            .rival_build
            .as_deref()
            .is_none_or(|b| st.rival_build.as_deref() == Some(b))
        && id_ok
}

fn published_claim_from_standing(
    st: &StandingComparison,
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> PublishedClaim {
    let hold_status = arm_holds
        .get(&st.rival_arm)
        .copied()
        .unwrap_or(HoldStatus::Published);
    let product = product_display_name(&st.candidate_arm)
        .unwrap_or(&st.candidate_arm)
        .to_owned();
    let id = st.claim_id.clone().unwrap_or_else(|| {
        format!(
            "{}-vs-{}-{}-{}-{}-c{}",
            st.candidate_arm,
            st.rival_arm,
            st.family,
            st.compile_axis.label(),
            st.guarantee_axis.label(),
            st.concurrency
        )
    });
    PublishedClaim {
        id,
        product,
        candidate_arm: st.candidate_arm.clone(),
        family: st.family.clone(),
        compile_axis: st.compile_axis,
        guarantee_axis: st.guarantee_axis,
        concurrency: st.concurrency,
        lifecycle: Some(st.lifecycle),
        workload_digest: Some(st.workload_digest.clone()),
        workload_size: st.workload_size,
        settings_profile: st.settings_profile.clone(),
        host_hard_hash: Some(st.host_hard_hash.clone()),
        candidate_allocator: st.candidate_allocator.clone(),
        rival_allocator: st.rival_allocator.clone(),
        candidate_build: st.candidate_build.clone(),
        rival_build: st.rival_build.clone(),
        metric: st.primary_metric,
        comparator: st.rival_arm.clone(),
        direction: if st.primary_metric.higher_is_better() {
            ClaimDirection::HigherIsBetter
        } else {
            ClaimDirection::LowerIsBetter
        },
        minimum_effect_delta: st.rope_delta,
        margin_convention: st.margin_convention,
        verdict: (!hold_status.is_held()).then_some(st.verdict),
        hold_status,
    }
}

pub(super) fn build_published_claims(
    run_dir: &Path,
    standings: &[StandingComparison],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> Result<Vec<PublishedClaim>, PublishError> {
    let claims_path = run_dir.join("claims.json");
    if claims_path.is_file() {
        let raw = std::fs::read_to_string(&claims_path).map_err(|source| PublishError::Io {
            path: claims_path.clone(),
            source,
        })?;
        let loaded: Vec<PublishedClaim> =
            serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
                reason: format!("parsing `{}`: {err}", claims_path.display()),
            })?;
        // Every entry in claims.json must uniquely resolve to a predeclared
        // standing recomputed from raw trials (rejecting undeclared or
        // ambiguous entries and never trusting pre-baked verdicts; #4787).
        let mut matched_indices: BTreeSet<usize> = BTreeSet::new();
        for claim in &loaded {
            let matches: Vec<usize> = standings
                .iter()
                .enumerate()
                .filter(|(_, st)| published_claim_matches_standing(claim, st))
                .map(|(idx, _)| idx)
                .collect();
            match matches.as_slice() {
                [idx] => {
                    if !matched_indices.insert(*idx) {
                        return Err(PublishError::InvalidClaimsEvidence {
                            reason: format!(
                                "claims.json contains duplicate entry matching claim `{}`",
                                claim.id
                            ),
                        });
                    }
                }
                [] => {
                    return Err(PublishError::InvalidClaimsEvidence {
                        reason: format!(
                            "claims.json declares claim `{}` ({}/{} vs {}) absent from predeclared claims manifest",
                            claim.id, claim.product, claim.family, claim.comparator
                        ),
                    });
                }
                _ => {
                    return Err(PublishError::InvalidClaimsEvidence {
                        reason: format!(
                            "claims.json entry `{}` ambiguously matches {} recomputed standings; full claim identity is required",
                            claim.id,
                            matches.len()
                        ),
                    });
                }
            }
        }
        if matched_indices.len() != standings.len() {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!(
                    "claims.json covers {} of {} predeclared standings; every planned claim must be accounted for",
                    matched_indices.len(),
                    standings.len()
                ),
            });
        }
    }

    Ok(standings
        .iter()
        .map(|st| published_claim_from_standing(st, arm_holds))
        .collect())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ConclusionScopeKey {
    pub(super) family: String,
    pub(super) host_hard_hash: String,
    pub(super) lifecycle: LifecycleKind,
    pub(super) workload_digest: String,
    pub(super) workload_size: Option<u64>,
    pub(super) compile_axis: CompileAxis,
    pub(super) guarantee_axis: GuaranteeAxis,
    pub(super) settings_profile: Option<String>,
    pub(super) concurrency: u32,
}

impl ConclusionScopeKey {
    pub(super) fn from_standing(st: &StandingComparison) -> Self {
        Self {
            family: st.family.clone(),
            host_hard_hash: st.host_hard_hash.clone(),
            lifecycle: st.lifecycle,
            workload_digest: st.workload_digest.clone(),
            workload_size: st.workload_size,
            compile_axis: st.compile_axis,
            guarantee_axis: st.guarantee_axis,
            settings_profile: st.settings_profile.clone(),
            concurrency: st.concurrency,
        }
    }

    pub(super) fn from_cell(cell: &CellThreePlusOneViews) -> Self {
        Self {
            family: cell.family.clone(),
            host_hard_hash: cell.host_hard_hash.clone(),
            lifecycle: cell.lifecycle,
            workload_digest: cell.workload_digest.clone(),
            workload_size: cell.workload_size,
            compile_axis: cell.compile_axis,
            guarantee_axis: cell.guarantee_axis,
            settings_profile: cell.settings_profile.clone(),
            concurrency: cell.concurrency,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct CellEligibilityKey {
    pub(super) family: String,
    pub(super) host_hard_hash: String,
    pub(super) lifecycle: LifecycleKind,
    pub(super) workload_digest: String,
    pub(super) workload_size: Option<u64>,
    pub(super) compile_axis: CompileAxis,
    pub(super) guarantee_axis: GuaranteeAxis,
    pub(super) settings_profile: Option<String>,
    pub(super) concurrency: u32,
    pub(super) network_profile: crate::types::NetworkLatencyProfile,
    pub(super) arm: String,
    pub(super) allocator: Option<String>,
}

impl CellEligibilityKey {
    pub(super) fn from_trial(trial: &Layer3TrialRecord) -> Self {
        Self {
            family: trial.family.clone(),
            host_hard_hash: trial.key.host_id.clone(),
            lifecycle: trial.lifecycle,
            workload_digest: trial.key.workload_digest.clone(),
            workload_size: trial.key.workload_size,
            compile_axis: trial.key.compile_axis,
            guarantee_axis: trial.key.guarantee_axis,
            settings_profile: trial.key.settings_profile.clone(),
            concurrency: trial.key.concurrency,
            network_profile: trial.network_profile,
            arm: trial.key.arm.clone(),
            allocator: trial.key.allocator.clone(),
        }
    }

    pub(super) fn from_cell(cell: &CellThreePlusOneViews) -> Self {
        Self {
            family: cell.family.clone(),
            host_hard_hash: cell.host_hard_hash.clone(),
            lifecycle: cell.lifecycle,
            workload_digest: cell.workload_digest.clone(),
            workload_size: cell.workload_size,
            compile_axis: cell.compile_axis,
            guarantee_axis: cell.guarantee_axis,
            settings_profile: cell.settings_profile.clone(),
            concurrency: cell.concurrency,
            network_profile: cell.network_profile,
            arm: cell.arm.clone(),
            allocator: cell.allocator.clone(),
        }
    }
}

pub(super) fn collect_ineligible_rival_cells(
    trials: &[Layer3TrialRecord],
) -> BTreeSet<CellEligibilityKey> {
    let mut ineligible = BTreeSet::new();
    for trial in trials {
        if !trial.is_active()
            || trial.is_descriptive_site_ledger()
            || is_first_party_arm(&trial.key.arm)
            || trial.key.arm.ends_with("@previous")
        {
            continue;
        }
        let action_failed = trial.action_witness.as_ref().is_some_and(|v| {
            !v.forced_dispatch_contract_ok
                || v.totals.reported_success_contradicted_by_site > 0
                || v.totals.tool_failed > 0
        });
        let correctness_failed = !trial.oracle_ok
            || trial.false_success_count > 0
            || !trial.witness_eligibility.is_eligible()
            || trial.surviving_children > 0
            || action_failed;
        if correctness_failed {
            ineligible.insert(CellEligibilityKey::from_trial(trial));
        }
    }
    ineligible
}

pub(super) fn arm_variant_label(arm: &str, allocator: Option<&str>) -> String {
    match allocator.map(str::trim).filter(|a| !a.is_empty()) {
        Some(alloc) => format!("{arm}[{alloc}]"),
        None => arm.to_owned(),
    }
}

pub(super) fn is_recovery_excluded(
    excluded_tools: &[ExcludedRecoveryTool],
    arm: &str,
    family: &str,
) -> bool {
    excluded_tools
        .iter()
        .any(|excl| excl.arm == arm && excl.family == family)
}

fn cell_metric_value(cell: &CellThreePlusOneViews, metric: PrimaryMetric) -> Option<f64> {
    let val = match metric {
        PrimaryMetric::ThroughputVerifiedPerSec => Some(cell.view1_raw.throughput_verified_per_sec),
        PrimaryMetric::WallMsPerVerified => cell.view2_per_verified.wall_ms_per_verified,
        PrimaryMetric::ComputeDensityUsdPer1k => {
            cell.view4_compute_density.usd_per_1k_verified.as_usd()
        }
        PrimaryMetric::DedicatedUsdPer1k => cell.view3_dedicated_host.usd_per_1k_verified.as_usd(),
        PrimaryMetric::PeakMemoryBytes => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "byte counts fit well within f64 for ranking comparison"
            )]
            let pss = match cell.view2_per_verified.peak_sum_pss_bytes {
                Metric::Measured(b) => Some(b as f64),
                _ => None,
            };
            pss
        }
    };
    val.filter(|v| v.is_finite() && *v > 0.0)
}

pub(super) fn build_best_rival_conclusions(
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
    arm_holds: &BTreeMap<String, HoldStatus>,
    excluded_tools: &[ExcludedRecoveryTool],
    ineligible_rival_cells: &BTreeSet<CellEligibilityKey>,
) -> Vec<BestRivalConclusion> {
    let mut metrics_by_scope: BTreeMap<ConclusionScopeKey, BTreeSet<PrimaryMetric>> =
        BTreeMap::new();
    for st in standings {
        if st.rival_arm.ends_with("@previous") {
            continue;
        }
        let scope = ConclusionScopeKey::from_standing(st);
        metrics_by_scope
            .entry(scope)
            .or_default()
            .insert(st.primary_metric);
    }

    let mut rival_cells_by_scope: BTreeMap<
        ConclusionScopeKey,
        BTreeMap<crate::types::NetworkLatencyProfile, Vec<&CellThreePlusOneViews>>,
    > = BTreeMap::new();
    for cell in views {
        if is_first_party_arm(&cell.arm) || cell.arm.ends_with("@previous") {
            continue;
        }
        let scope = ConclusionScopeKey::from_cell(cell);
        rival_cells_by_scope
            .entry(scope)
            .or_default()
            .entry(cell.network_profile)
            .or_default()
            .push(cell);
    }

    let mut out = Vec::new();
    for (scope, metrics) in metrics_by_scope {
        let Some(by_network) = rival_cells_by_scope.get(&scope) else {
            continue;
        };
        for (&network_profile, rival_cells) in by_network {
            let held_arms: Vec<String> = rival_cells
                .iter()
                .filter(|cell| arm_holds.get(&cell.arm).is_some_and(|h| h.is_held()))
                .map(|cell| cell.arm.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            for &primary_metric in &metrics {
                out.push(evaluate_best_rival_for_scope(
                    &scope,
                    network_profile,
                    primary_metric,
                    rival_cells,
                    &held_arms,
                    excluded_tools,
                    ineligible_rival_cells,
                ));
            }
        }
    }
    out
}

#[expect(
    clippy::too_many_lines,
    reason = "best-rival scope evaluator keeps hold deferral, feasibility filtering, missing-price unavailability, and completion-ordered ranking cohesive"
)]
fn evaluate_best_rival_for_scope(
    scope: &ConclusionScopeKey,
    network_profile: crate::types::NetworkLatencyProfile,
    primary_metric: PrimaryMetric,
    rival_cells: &[&CellThreePlusOneViews],
    held_arms: &[String],
    excluded_tools: &[ExcludedRecoveryTool],
    ineligible_rival_cells: &BTreeSet<CellEligibilityKey>,
) -> BestRivalConclusion {
    if !held_arms.is_empty() {
        let reason = format!(
            "deferred best-rival conclusion for `{}` ({}) while rival(s) {} remain under 14-day maintainer review",
            scope.family,
            primary_metric.label(),
            held_arms.join(", ")
        );
        return BestRivalConclusion {
            family: scope.family.clone(),
            host_hard_hash: scope.host_hard_hash.clone(),
            lifecycle: scope.lifecycle,
            workload_digest: scope.workload_digest.clone(),
            workload_size: scope.workload_size,
            compile_axis: scope.compile_axis,
            guarantee_axis: scope.guarantee_axis,
            settings_profile: scope.settings_profile.clone(),
            concurrency: scope.concurrency,
            network_profile,
            primary_metric,
            status: DependentConclusionStatus::Deferred {
                held_arms: held_arms.to_vec(),
                reason,
            },
            best_rival_arm: None,
            best_rival_allocator: None,
            best_rival_value: None,
            eligible_rivals: Vec::new(),
            ineligible_rivals: Vec::new(),
        };
    }

    let mut eligible: Vec<(String, Option<String>, usize, usize, f64)> = Vec::new();
    let mut ineligible: BTreeSet<String> = BTreeSet::new();
    let mut feasible_missing_price = false;
    let mut any_verified_delivery = false;
    for &cell in rival_cells {
        if cell.view1_raw.verified_results > 0 {
            any_verified_delivery = true;
        }
        let label = arm_variant_label(&cell.arm, cell.allocator.as_deref());
        let is_feasible = cell.invalidation.is_valid()
            && cell.feasibility == FeasibilityStatus::MeetsFloor
            && cell.view1_raw.verified_results > 0
            && cell.view1_raw.false_success_count == 0
            && !is_recovery_excluded(excluded_tools, &cell.arm, &cell.family)
            && !ineligible_rival_cells.contains(&CellEligibilityKey::from_cell(cell));
        if !is_feasible {
            ineligible.insert(label);
            continue;
        }
        if let Some(val) = cell_metric_value(cell, primary_metric) {
            eligible.push((
                label,
                cell.allocator.clone(),
                cell.blocks_completed,
                cell.blocks_total,
                val,
            ));
        } else {
            if matches!(
                primary_metric,
                PrimaryMetric::ComputeDensityUsdPer1k | PrimaryMetric::DedicatedUsdPer1k
            ) {
                feasible_missing_price = true;
            }
            ineligible.insert(label);
        }
    }

    if matches!(
        primary_metric,
        PrimaryMetric::ComputeDensityUsdPer1k | PrimaryMetric::DedicatedUsdPer1k
    ) && (feasible_missing_price || !any_verified_delivery)
    {
        let reason = if any_verified_delivery {
            format!(
                "best-rival rank unavailable for `{}` ({}): missing required compute Price table unit rate",
                scope.family,
                primary_metric.label()
            )
        } else {
            format!(
                "best-rival rank unavailable for `{}` ({}): zero verified deliveries",
                scope.family,
                primary_metric.label()
            )
        };
        return BestRivalConclusion {
            family: scope.family.clone(),
            host_hard_hash: scope.host_hard_hash.clone(),
            lifecycle: scope.lifecycle,
            workload_digest: scope.workload_digest.clone(),
            workload_size: scope.workload_size,
            compile_axis: scope.compile_axis,
            guarantee_axis: scope.guarantee_axis,
            settings_profile: scope.settings_profile.clone(),
            concurrency: scope.concurrency,
            network_profile,
            primary_metric,
            status: DependentConclusionStatus::Unavailable { reason },
            best_rival_arm: None,
            best_rival_allocator: None,
            best_rival_value: None,
            eligible_rivals: Vec::new(),
            ineligible_rivals: ineligible.into_iter().collect(),
        };
    }

    let higher = primary_metric.higher_is_better();
    // Enforce ADR 0025 (#4674): a faster arm with worse completion (e.g. 98/100)
    // cannot outrank a rival with strictly higher verified completion (e.g. 99/100).
    eligible.sort_by(|a, b| {
        let completion_ord = (b.2 as u128 * a.3 as u128).cmp(&(a.2 as u128 * b.3 as u128));
        let metric_ord = if higher {
            b.4.total_cmp(&a.4)
        } else {
            a.4.total_cmp(&b.4)
        };
        completion_ord.then(metric_ord).then_with(|| a.0.cmp(&b.0))
    });
    let (best_rival_arm, best_rival_allocator, best_rival_value) = eligible
        .first()
        .map_or((None, None, None), |(label, alloc, _, _, val)| {
            (Some(label.clone()), alloc.clone(), Some(*val))
        });
    BestRivalConclusion {
        family: scope.family.clone(),
        host_hard_hash: scope.host_hard_hash.clone(),
        lifecycle: scope.lifecycle,
        workload_digest: scope.workload_digest.clone(),
        workload_size: scope.workload_size,
        compile_axis: scope.compile_axis,
        guarantee_axis: scope.guarantee_axis,
        settings_profile: scope.settings_profile.clone(),
        concurrency: scope.concurrency,
        network_profile,
        primary_metric,
        status: DependentConclusionStatus::Published,
        best_rival_arm,
        best_rival_allocator,
        best_rival_value,
        eligible_rivals: eligible
            .into_iter()
            .map(|(label, _, _, _, _)| label)
            .collect(),
        ineligible_rivals: ineligible.into_iter().collect(),
    }
}

pub(super) fn build_published_trial_summary(
    trials: &[Layer3TrialRecord],
    arm_holds: &BTreeMap<String, HoldStatus>,
) -> PublishedTrialSummary {
    let active: Vec<&Layer3TrialRecord> = trials.iter().filter(|t| t.is_active()).collect();
    let mut published_trials = Vec::new();
    let mut held_competitors = BTreeMap::new();
    for trial in &active {
        let hold = arm_holds
            .get(&trial.key.arm)
            .copied()
            .unwrap_or(HoldStatus::Published);
        if hold.is_held() {
            held_competitors
                .entry(trial.key.arm.clone())
                .or_insert_with(|| hold.display_label());
        } else {
            published_trials.push((*trial).clone());
        }
    }
    PublishedTrialSummary {
        total_active_trials: active.len(),
        published_trials,
        held_competitors,
    }
}
