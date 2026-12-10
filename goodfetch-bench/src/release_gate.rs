//! Fail-closed `just bench release-gate` evaluator (spec #4144, ticket #4173).
//!
//! Fixes P0 bug A completely: missing files, empty arrays, missing required
//! products (`collie`, `foxhound`), missing required families, zero verified
//! attempts, `B < 5` unranked cells, or unpropagated invalidations ALWAYS exit
//! non-zero (`75` for `insufficient_data`, `1` for `failed`), never `pass`.
//!
//! Preserves the exact `ReleaseGateDecision` JSON fields (`decision`,
//! `blocking_reasons`, `behind_competitors`) expected by `ci/release/rc-benchmark.sh`.
//! Size: one cohesive concern — fail-closed ADR 0025 release-gate evaluator
//! (input/summary loading, calibrated-config enforcement, invalidation and
//! coverage guards, paired-block Standings regression checks, and Baseline-0
//! establishment summaries).
#![expect(
    clippy::disallowed_methods,
    reason = "release-gate reads campaign files and directories synchronously from disk (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::calibration::{
    CalibrationConfig, CalibrationConfigError, load_builtin_calibrated, load_builtin_calibration,
    load_calibrated_from_path,
};
use crate::stats::{
    MIN_EXPLORATORY_BLOCKS, PairedStatsConfig, StandingComparison, StandingVerdict,
    compare_campaign_arms,
};
use crate::trial_schema::{InvalidationState, Layer3TrialRecord, parse_ndjson};
use crate::views::{CellThreePlusOneViews, ComputeRateCard, build_views};

/// Schema version stamped on every `release-gate` JSON decision.
pub const RELEASE_GATE_SCHEMA_VERSION: &str = "goodfetch-bench.release-gate.v1";

/// Release-gate execution mode (`release` or `patch-correctness-only`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ReleaseGateMode {
    /// Full minor/major release gate: checks correctness, invalidations, required
    /// products/families, and regressions against the previous release.
    #[default]
    Release,
    /// Patch correctness-only mode: verifies correctness, oracle compliance, and
    /// zero invalidations without gating on minor performance variance.
    PatchCorrectnessOnly,
}

/// Top-level fail-closed release-gate verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseGateDecisionKind {
    /// Every required product, family, verification, and regression check passed (exit 0).
    Pass,
    /// Missing files, empty inputs, missing products/families, `B < 5`, or host invalidation (exit 75).
    InsufficientData,
    /// Correctness failure, oracle failure, regression beyond delta, or unpropagated invalidation (exit 1).
    Failed,
    /// Release blocked by summary-row correctness or regression gate (`ci/release/rc-benchmark.sh`, exit 1).
    Block,
}

impl ReleaseGateDecisionKind {
    /// Exit code matching `ci/release/rc-benchmark.sh` (`0` pass, `75` `insufficient_data`, `1` failed/block).
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Pass => 0,
            Self::InsufficientData => 75,
            Self::Failed | Self::Block => 1,
        }
    }
}

/// Structured blocking reason emitted in `ReleaseGateDecision::blocking_reasons`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockingReason {
    /// Product name (`collie`, `foxhound`, or `all`).
    pub product: String,
    /// Family or capability involved.
    pub family_or_capability: String,
    /// Machine-readable reason kind.
    pub kind: String,
    /// Actionable human explanation.
    pub message: String,
}

/// Behind-competitor row surfaced for owner acceptance without blocking release (ADR 0025).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BehindCompetitorRow {
    /// Goodfetch Product name.
    pub product: String,
    /// ADR 0025 family name.
    pub family: String,
    /// Rival competitor name.
    pub competitor: String,
    /// Metric name.
    pub metric: String,
    /// Measured gap description.
    pub gap: String,
    /// Measured root cause.
    pub measured_cause: String,
    /// Planned next optimization cut.
    pub next_cut: String,
}

/// Structured input manifest accepted by `goodfetch-bench release-gate <input>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReleaseGateInput {
    /// Candidate Product version.
    pub candidate_version: String,
    /// Required Products that must be present with verified attempts (default: `["collie", "foxhound"]`).
    #[serde(default = "default_required_products")]
    pub required_products: Vec<String>,
    /// Required families per Product (`product -> [families...]`).
    #[serde(default)]
    pub required_families: BTreeMap<String, Vec<String>>,
    /// Candidate raw Layer 3 NDJSON trials (inline).
    #[serde(default)]
    pub candidate_trials: Vec<Layer3TrialRecord>,
    /// Optional path to candidate NDJSON trial file relative to input JSON.
    #[serde(default)]
    pub candidate_trials_path: Option<PathBuf>,
    /// Previous release raw Layer 3 NDJSON trials for regression gating.
    #[serde(default)]
    pub previous_release_trials: Vec<Layer3TrialRecord>,
    /// Optional path to previous release NDJSON trial file relative to input JSON.
    #[serde(default)]
    pub previous_release_trials_path: Option<PathBuf>,
    /// Pre-declared claims (must not be empty in `release` mode if supplied explicitly).
    #[serde(default)]
    pub claims: Vec<String>,
    /// Optional explicit rate card override (defaults to [`ComputeRateCard::default_public`]).
    #[serde(default = "ComputeRateCard::default_public")]
    pub rate_card: ComputeRateCard,
    /// ROPE half-width `Δ` on the log-ratio scale (default: `0.05`).
    #[serde(default = "default_rope_delta")]
    pub rope_delta: f64,
    /// Optional flag asserting whether upstream views already propagated invalidations
    /// (`Some(false)` triggers an explicit `unpropagated_invalidation` failure).
    #[serde(default)]
    pub declared_views_valid: Option<bool>,
    /// Optional explicit calibration configuration (`calibrated = true` required in `release` mode).
    /// When omitted in `release` mode, the built-in `calibration.toml` is validated via
    /// [`crate::calibration::load_builtin_calibrated`] and rejected if uncalibrated.
    #[serde(default)]
    pub calibration: Option<CalibrationConfig>,
    /// Optional path to `calibration.toml` relative to the input JSON file.
    #[serde(default)]
    pub calibration_path: Option<PathBuf>,
}

fn default_required_products() -> Vec<String> {
    vec!["collie".to_owned(), "foxhound".to_owned()]
}

fn default_rope_delta() -> f64 {
    load_builtin_calibration().rope_delta
}

/// Non-empty Baseline 0 establishment summary emitted when `release-gate` passes
/// with no prior release trials (`#4179`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEstablishedSummary {
    /// Candidate version establishing this baseline.
    pub candidate_version: String,
    /// Verified Products present in the established baseline.
    pub products: Vec<String>,
    /// Verified ADR 0025 families present in the established baseline.
    pub families: Vec<String>,
    /// Number of valid, verified candidate cells in the baseline.
    pub verified_cells: usize,
    /// Total active candidate trial records anchored in this baseline.
    pub total_active_trials: usize,
}

/// Complete fail-closed JSON output of `goodfetch-bench release-gate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReleaseGateDecision {
    /// Schema version string.
    pub schema_version: String,
    /// Final verdict (`pass`, `insufficient_data`, or `failed`).
    pub decision: ReleaseGateDecisionKind,
    /// Mode evaluated (`release` or `patch-correctness-only`).
    pub mode: ReleaseGateMode,
    /// Blocking reasons (empty iff `decision == Pass`).
    pub blocking_reasons: Vec<BlockingReason>,
    /// Behind-competitor rows for owner acceptance (never block release alone).
    pub behind_competitors: Vec<BehindCompetitorRow>,
    /// Invalidated cells discovered and propagated.
    pub invalidated_cells: Vec<String>,
    /// Computed ADR 0025 3+1 views for candidate trials.
    pub views: Vec<CellThreePlusOneViews>,
    /// Paired-block Standings computed across candidate vs rival / previous release arms.
    pub standings: Vec<StandingComparison>,
    /// Populated when `decision == Pass` on an initial Baseline 0 dataset with no prior release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_established: Option<BaselineEstablishedSummary>,
}

/// Evaluates `release-gate` from a file or directory path, failing closed on any
/// missing file, empty directory, parse error, missing product/family, or invalidation.
#[must_use]
pub fn evaluate_release_gate_path(path: &Path, mode: ReleaseGateMode) -> ReleaseGateDecision {
    if !path.exists() {
        return fail_closed_insufficient(
            mode,
            "missing_input",
            format!("release-gate input `{}` does not exist", path.display()),
        );
    }

    let input_file = if path.is_dir() {
        let candidate_json = path.join("gate-input.json");
        if candidate_json.is_file() {
            candidate_json
        } else {
            return fail_closed_insufficient(
                mode,
                "empty_or_missing_gate_input",
                format!(
                    "directory `{}` contains no `gate-input.json` (empty directories never pass release-gate)",
                    path.display()
                ),
            );
        }
    } else {
        path.to_path_buf()
    };

    let raw = match std::fs::read_to_string(&input_file) {
        Ok(s) if !s.trim().is_empty() => s,
        Ok(_) => {
            return fail_closed_insufficient(
                mode,
                "empty_input_file",
                format!("release-gate input `{}` is empty", input_file.display()),
            );
        }
        Err(err) => {
            return fail_closed_insufficient(
                mode,
                "unreadable_input",
                format!("failed reading `{}`: {err}", input_file.display()),
            );
        }
    };

    // Summary-row release-gate input format (`ci/release/rc-benchmark.sh` & ADR 0025).
    if let Ok(raw_value) = serde_json::from_str::<serde_json::Value>(&raw)
        && raw_value.get("candidate_rows").is_some()
    {
        return evaluate_summary_gate_value(&raw_value, &input_file, mode);
    }

    let mut input: ReleaseGateInput = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            return ReleaseGateDecision {
                schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
                decision: ReleaseGateDecisionKind::Failed,
                mode,
                blocking_reasons: vec![BlockingReason {
                    product: "all".to_owned(),
                    family_or_capability: "schema".to_owned(),
                    kind: "invalid_gate_input".to_owned(),
                    message: format!("failed parsing `{}`: {err}", input_file.display()),
                }],
                behind_competitors: Vec::new(),
                invalidated_cells: Vec::new(),
                views: Vec::new(),
                standings: Vec::new(),
                baseline_established: None,
            };
        }
    };

    let base_dir = input_file.parent().unwrap_or_else(|| Path::new("."));
    if mode == ReleaseGateMode::Release
        && input.calibration.is_none()
        && let Some(rel) = &input.calibration_path
    {
        match load_calibrated_relative(base_dir, rel, mode) {
            Ok(cfg) => input.calibration = Some(cfg),
            Err(decision) => return *decision,
        }
    }
    if let Some(rel) = &input.candidate_trials_path {
        let full = if rel.is_absolute() {
            rel.clone()
        } else {
            base_dir.join(rel)
        };
        match load_ndjson_file(&full) {
            Ok(mut rows) => input.candidate_trials.append(&mut rows),
            Err(msg) => return fail_closed_insufficient(mode, "missing_candidate_trials", msg),
        }
    }
    if let Some(rel) = &input.previous_release_trials_path {
        let full = if rel.is_absolute() {
            rel.clone()
        } else {
            base_dir.join(rel)
        };
        match load_ndjson_file(&full) {
            Ok(mut rows) => input.previous_release_trials.append(&mut rows),
            Err(msg) => return fail_closed_insufficient(mode, "missing_previous_trials", msg),
        }
    }

    evaluate_release_gate_input(&input, mode)
}

/// Evaluates `release-gate` over an in-memory [`ReleaseGateInput`].
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "release-gate input evaluator keeps required-product/claim/trial guards, view aggregation, invalidation, standings, and baseline_established summary cohesive"
)]
pub fn evaluate_release_gate_input(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
) -> ReleaseGateDecision {
    let mut blocking = Vec::new();
    let mut behind_competitors = Vec::new();
    let mut invalidated_cells = Vec::new();
    let mut saw_insufficient = false;
    let mut saw_hard_failure = false;

    if mode == ReleaseGateMode::Release {
        let calibration_check = match &input.calibration {
            Some(cfg) => cfg.require_calibrated(),
            None => load_builtin_calibrated().map(|_| ()),
        };
        record_calibration_error(
            calibration_check,
            &mut blocking,
            &mut saw_insufficient,
            &mut saw_hard_failure,
        );
    } else if let Some(cfg) = &input.calibration {
        record_calibration_error(
            cfg.validate(),
            &mut blocking,
            &mut saw_insufficient,
            &mut saw_hard_failure,
        );
    }

    if input.required_products.is_empty() {
        saw_insufficient = true;
        blocking.push(BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "products".to_owned(),
            kind: "empty_required_products".to_owned(),
            message: "required_products must not be empty".to_owned(),
        });
    }

    if mode == ReleaseGateMode::Release && input.claims.is_empty() {
        saw_insufficient = true;
        blocking.push(BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "claims".to_owned(),
            kind: "empty_claims".to_owned(),
            message: "release mode requires at least one pre-declared claim".to_owned(),
        });
    }

    let active_candidates: Vec<&Layer3TrialRecord> = input
        .candidate_trials
        .iter()
        .filter(|r| r.is_active())
        .collect();
    if active_candidates.is_empty() {
        saw_insufficient = true;
        blocking.push(BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "trials".to_owned(),
            kind: "empty_candidate_trials".to_owned(),
            message: "candidate_trials is empty; release-gate fails closed".to_owned(),
        });
    }

    let views = match build_views(&input.candidate_trials, &input.rate_card) {
        Ok(v) => v,
        Err(err) => {
            return ReleaseGateDecision {
                schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
                decision: ReleaseGateDecisionKind::Failed,
                mode,
                blocking_reasons: vec![BlockingReason {
                    product: "all".to_owned(),
                    family_or_capability: "views".to_owned(),
                    kind: "view_aggregation_failed".to_owned(),
                    message: err.to_string(),
                }],
                behind_competitors,
                invalidated_cells,
                views: Vec::new(),
                standings: Vec::new(),
                baseline_established: None,
            };
        }
    };

    check_invalidations_and_correctness(
        input,
        &views,
        &mut blocking,
        &mut invalidated_cells,
        &mut saw_insufficient,
        &mut saw_hard_failure,
    );
    check_required_coverage(input, &views, mode, &mut blocking, &mut saw_insufficient);

    let standings = evaluate_standings_and_regressions(
        input,
        mode,
        &mut blocking,
        &mut behind_competitors,
        &mut saw_hard_failure,
    );

    let decision = if saw_hard_failure {
        ReleaseGateDecisionKind::Failed
    } else if saw_insufficient || !blocking.is_empty() {
        ReleaseGateDecisionKind::InsufficientData
    } else {
        ReleaseGateDecisionKind::Pass
    };

    let baseline_established =
        if decision == ReleaseGateDecisionKind::Pass && input.previous_release_trials.is_empty() {
            Some(build_baseline_established(
                &input.candidate_version,
                &views,
                active_candidates.len(),
            ))
        } else {
            None
        };

    ReleaseGateDecision {
        schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
        decision,
        mode,
        blocking_reasons: blocking,
        behind_competitors,
        invalidated_cells,
        views,
        standings,
        baseline_established,
    }
}

fn build_baseline_established(
    candidate_version: &str,
    views: &[CellThreePlusOneViews],
    total_active_trials: usize,
) -> BaselineEstablishedSummary {
    let mut products = BTreeSet::new();
    let mut families = BTreeSet::new();
    let mut verified_cells = 0usize;
    for view in views {
        if view.invalidation.is_valid() && view.view1_raw.verified_results > 0 {
            products.insert(view.product.clone());
            families.insert(view.family.clone());
            verified_cells += 1;
        }
    }
    BaselineEstablishedSummary {
        candidate_version: candidate_version.to_owned(),
        products: products.into_iter().collect(),
        families: families.into_iter().collect(),
        verified_cells,
        total_active_trials,
    }
}

fn check_invalidations_and_correctness(
    input: &ReleaseGateInput,
    views: &[CellThreePlusOneViews],
    blocking: &mut Vec<BlockingReason>,
    invalidated_cells: &mut Vec<String>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    let any_raw_invalidated = input
        .candidate_trials
        .iter()
        .filter(|r| r.is_active())
        .any(|r| !r.invalidation.is_valid());
    if any_raw_invalidated && input.declared_views_valid == Some(true) {
        *saw_hard_failure = true;
        blocking.push(BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "invalidation".to_owned(),
            kind: "unpropagated_invalidation".to_owned(),
            message: "raw trials contain invalidations that were not propagated to derived views"
                .to_owned(),
        });
    }

    for view in views {
        if !view.invalidation.is_valid() {
            let cell_id = format!(
                "{}:{}:{}:c{}",
                view.product, view.family, view.arm, view.concurrency
            );
            invalidated_cells.push(cell_id);
            match &view.invalidation {
                InvalidationState::InvalidatedHost { reason }
                | InvalidationState::InvalidatedNetwork { reason } => {
                    *saw_insufficient = true;
                    blocking.push(BlockingReason {
                        product: view.product.clone(),
                        family_or_capability: view.family.clone(),
                        kind: view.invalidation.label().to_owned(),
                        message: reason.clone(),
                    });
                }
                InvalidationState::InvalidatedOracle { reason } => {
                    *saw_hard_failure = true;
                    blocking.push(BlockingReason {
                        product: view.product.clone(),
                        family_or_capability: view.family.clone(),
                        kind: "invalidated_oracle".to_owned(),
                        message: reason.clone(),
                    });
                }
                InvalidationState::Valid => {}
            }
        }

        if view.view1_raw.verified_results == 0 {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: view.product.clone(),
                family_or_capability: view.family.clone(),
                kind: "zero_verified_attempts".to_owned(),
                message: format!(
                    "arm `{}` reported 0 verified results across {} block(s)",
                    view.arm, view.blocks_total
                ),
            });
        }

        if view.view1_raw.false_success_count > 0 {
            *saw_hard_failure = true;
            blocking.push(BlockingReason {
                product: view.product.clone(),
                family_or_capability: view.family.clone(),
                kind: "oracle_false_success".to_owned(),
                message: format!(
                    "arm `{}` had {} false-success count(s) refuted by the independent oracle",
                    view.arm, view.view1_raw.false_success_count
                ),
            });
        }
    }
}

fn check_required_coverage(
    input: &ReleaseGateInput,
    views: &[CellThreePlusOneViews],
    mode: ReleaseGateMode,
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
) {
    let mut products_present: BTreeSet<&str> = BTreeSet::new();
    let mut families_by_product: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut blocks_by_product_family: BTreeMap<(&str, &str), usize> = BTreeMap::new();

    for view in views {
        if view.view1_raw.verified_results > 0 && view.invalidation.is_valid() {
            products_present.insert(view.product.as_str());
            families_by_product
                .entry(view.product.as_str())
                .or_default()
                .insert(view.family.as_str());
            let entry = blocks_by_product_family
                .entry((view.product.as_str(), view.family.as_str()))
                .or_insert(0);
            *entry = (*entry).max(view.blocks_completed);
        }
    }

    for req_product in &input.required_products {
        if !products_present.contains(req_product.as_str()) {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: req_product.clone(),
                family_or_capability: "coverage".to_owned(),
                kind: "missing_required_product".to_owned(),
                message: format!("required product `{req_product}` has no verified attempts"),
            });
        }
        if let Some(req_families) = input.required_families.get(req_product) {
            if req_families.is_empty() {
                *saw_insufficient = true;
                blocking.push(BlockingReason {
                    product: req_product.clone(),
                    family_or_capability: "families".to_owned(),
                    kind: "empty_required_families".to_owned(),
                    message: format!("required_families for `{req_product}` is empty"),
                });
            }
            for fam in req_families {
                let present = families_by_product
                    .get(req_product.as_str())
                    .is_some_and(|set| set.contains(fam.as_str()));
                if !present {
                    *saw_insufficient = true;
                    blocking.push(BlockingReason {
                        product: req_product.clone(),
                        family_or_capability: fam.clone(),
                        kind: "missing_required_family".to_owned(),
                        message: format!(
                            "required family `{fam}` for product `{req_product}` is missing"
                        ),
                    });
                } else if mode == ReleaseGateMode::Release {
                    let blocks = blocks_by_product_family
                        .get(&(req_product.as_str(), fam.as_str()))
                        .copied()
                        .unwrap_or(0);
                    if blocks < MIN_EXPLORATORY_BLOCKS {
                        *saw_insufficient = true;
                        blocking.push(BlockingReason {
                            product: req_product.clone(),
                            family_or_capability: fam.clone(),
                            kind: "insufficient_blocks".to_owned(),
                            message: format!(
                                "family `{fam}` has {blocks} completed blocks (< {MIN_EXPLORATORY_BLOCKS} minimum)"
                            ),
                        });
                    }
                }
            }
        } else if mode == ReleaseGateMode::Release {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: req_product.clone(),
                family_or_capability: "families".to_owned(),
                kind: "missing_required_families".to_owned(),
                message: format!("required_families omits product `{req_product}` in release mode"),
            });
        }
    }
}

fn evaluate_standings_and_regressions(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
    blocking: &mut Vec<BlockingReason>,
    behind_competitors: &mut Vec<BehindCompetitorRow>,
    saw_hard_failure: &mut bool,
) -> Vec<StandingComparison> {
    let mut combined = input.candidate_trials.clone();
    for prev in &input.previous_release_trials {
        let mut tagged = prev.clone();
        if !tagged.key.arm.ends_with("@previous") {
            tagged.key.arm = format!("{}@previous", tagged.key.arm);
        }
        combined.push(tagged);
    }

    let candidate_arms: Vec<&str> = input.required_products.iter().map(String::as_str).collect();
    let cfg = PairedStatsConfig::confirmatory(
        input.required_products.first().cloned().unwrap_or_default(),
    )
    .with_rope_delta(input.rope_delta)
    .with_rate_card(input.rate_card.clone());
    let all_standings = compare_campaign_arms(&combined, &candidate_arms, &cfg);
    for st in &all_standings {
        if st.rival_arm.ends_with("@previous") {
            if mode == ReleaseGateMode::Release && st.verdict == StandingVerdict::Behind {
                *saw_hard_failure = true;
                blocking.push(BlockingReason {
                    product: st.candidate_arm.clone(),
                    family_or_capability: st.family.clone(),
                    kind: "performance_regression".to_owned(),
                    message: format!(
                        "regressed vs previous release on `{}`: {}",
                        st.primary_metric.label(),
                        st.reason
                    ),
                });
            }
        } else if st.verdict == StandingVerdict::Behind {
            // ADR 0025: behind-competitor rows are surfaced for owner acceptance, never block release alone.
            let gap = st.effect_ratio_geomean.map_or_else(
                || "behind".to_owned(),
                |r| format!("{r:.3}x vs {}", st.rival_arm),
            );
            behind_competitors.push(BehindCompetitorRow {
                product: st.candidate_arm.clone(),
                family: st.family.clone(),
                competitor: st.rival_arm.clone(),
                metric: st.primary_metric.label().to_owned(),
                gap,
                measured_cause: st.reason.clone(),
                next_cut: "pending owner review".to_owned(),
            });
        }
    }
    all_standings
}

fn load_ndjson_file(path: &Path) -> Result<Vec<Layer3TrialRecord>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed reading NDJSON trials `{}`: {err}", path.display()))?;
    parse_ndjson(&raw).map_err(|err| format!("failed parsing `{}`: {err}", path.display()))
}

fn fail_closed_insufficient(
    mode: ReleaseGateMode,
    kind: &str,
    message: String,
) -> ReleaseGateDecision {
    ReleaseGateDecision {
        schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
        decision: ReleaseGateDecisionKind::InsufficientData,
        mode,
        blocking_reasons: vec![BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "input".to_owned(),
            kind: kind.to_owned(),
            message,
        }],
        behind_competitors: Vec::new(),
        invalidated_cells: Vec::new(),
        views: Vec::new(),
        standings: Vec::new(),
        baseline_established: None,
    }
}

fn load_calibrated_relative(
    base_dir: &Path,
    rel: &Path,
    mode: ReleaseGateMode,
) -> Result<CalibrationConfig, Box<ReleaseGateDecision>> {
    let full = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        base_dir.join(rel)
    };
    load_calibrated_from_path(&full).map_err(|err| {
        let msg = err.to_string();
        Box::new(match err {
            CalibrationConfigError::Io { .. } => {
                fail_closed_insufficient(mode, "missing_calibration_config", msg)
            }
            CalibrationConfigError::Uncalibrated { .. } => {
                fail_closed_insufficient(mode, "uncalibrated_config", msg)
            }
            _ => fail_closed_failed(mode, "invalid_calibration_config", msg),
        })
    })
}

fn record_calibration_error(
    result: Result<(), CalibrationConfigError>,
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    let Err(err) = result else {
        return;
    };
    let kind = match &err {
        CalibrationConfigError::Io { .. } => {
            *saw_insufficient = true;
            "missing_calibration_config"
        }
        CalibrationConfigError::Uncalibrated { .. } => {
            *saw_insufficient = true;
            "uncalibrated_config"
        }
        _ => {
            *saw_hard_failure = true;
            "invalid_calibration_config"
        }
    };
    blocking.push(BlockingReason {
        product: "all".to_owned(),
        family_or_capability: "calibration".to_owned(),
        kind: kind.to_owned(),
        message: err.to_string(),
    });
}

fn fail_closed_failed(mode: ReleaseGateMode, kind: &str, message: String) -> ReleaseGateDecision {
    ReleaseGateDecision {
        schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
        decision: ReleaseGateDecisionKind::Failed,
        mode,
        blocking_reasons: vec![BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "calibration".to_owned(),
            kind: kind.to_owned(),
            message,
        }],
        behind_competitors: Vec::new(),
        invalidated_cells: Vec::new(),
        views: Vec::new(),
        standings: Vec::new(),
        baseline_established: None,
    }
}

#[derive(Debug, Deserialize)]
struct SummaryClaim {
    family: String,
    product: String,
    primary_metric: String,
    delta: f64,
    #[serde(default)]
    delta_approved_by_owner: bool,
}

#[derive(Debug, Deserialize)]
struct SummaryRow {
    family: String,
    product: String,
    #[serde(default)]
    is_competitor: bool,
    #[serde(default = "default_true")]
    gate_passed: bool,
    #[serde(default)]
    verified: u64,
    #[serde(default)]
    false_success: u64,
    #[serde(default)]
    failed: u64,
    #[serde(default)]
    primary_metric_value: Option<f64>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct SummaryHost {
    #[serde(default)]
    refused_by_host_gates: bool,
}

#[derive(Debug, Deserialize)]
struct SummaryGateInput {
    #[serde(default)]
    claims: Vec<SummaryClaim>,
    candidate_rows: Vec<SummaryRow>,
    #[serde(default)]
    previous_release_rows: Vec<SummaryRow>,
    #[serde(default)]
    behind_competitors: Vec<BehindCompetitorRow>,
    #[serde(default)]
    host: Option<SummaryHost>,
    #[serde(default)]
    calibration: Option<CalibrationConfig>,
    #[serde(default)]
    calibration_path: Option<PathBuf>,
}

fn evaluate_summary_gate_value(
    raw: &serde_json::Value,
    input_file: &Path,
    mode: ReleaseGateMode,
) -> ReleaseGateDecision {
    let parsed: SummaryGateInput = match serde_json::from_value(raw.clone()) {
        Ok(val) => val,
        Err(err) => {
            return ReleaseGateDecision {
                schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
                decision: ReleaseGateDecisionKind::Block,
                mode,
                blocking_reasons: vec![BlockingReason {
                    product: "all".to_owned(),
                    family_or_capability: "schema".to_owned(),
                    kind: "invalid_gate_input".to_owned(),
                    message: format!("failed parsing `{}`: {err}", input_file.display()),
                }],
                behind_competitors: Vec::new(),
                invalidated_cells: Vec::new(),
                views: Vec::new(),
                standings: Vec::new(),
                baseline_established: None,
            };
        }
    };

    if parsed
        .host
        .as_ref()
        .is_some_and(|h| h.refused_by_host_gates)
    {
        return fail_closed_insufficient(
            mode,
            "host_gate_refused",
            "host gates refused the benchmark run".to_owned(),
        );
    }

    let first_party_rows: Vec<&SummaryRow> = parsed
        .candidate_rows
        .iter()
        .filter(|r| !r.is_competitor)
        .collect();
    if first_party_rows.is_empty() {
        return fail_closed_insufficient(
            mode,
            "empty_candidate_rows",
            "candidate_rows holds no first-party rows; release-gate fails closed".to_owned(),
        );
    }

    let mut blocking = Vec::new();
    let mut saw_insufficient = false;
    let mut saw_hard_failure = false;

    if mode == ReleaseGateMode::Release {
        check_summary_calibration(
            &parsed,
            input_file,
            &mut blocking,
            &mut saw_insufficient,
            &mut saw_hard_failure,
        );
    }

    check_summary_rows(
        &first_party_rows,
        &mut blocking,
        &mut saw_insufficient,
        &mut saw_hard_failure,
    );

    if mode == ReleaseGateMode::Release {
        if parsed.claims.is_empty() {
            saw_insufficient = true;
            blocking.push(BlockingReason {
                product: "all".to_owned(),
                family_or_capability: "claims".to_owned(),
                kind: "empty_claims".to_owned(),
                message: "release mode requires at least one pre-declared claim".to_owned(),
            });
        } else {
            check_summary_regressions(
                &parsed,
                &first_party_rows,
                &mut blocking,
                &mut saw_insufficient,
                &mut saw_hard_failure,
            );
        }
    }

    let decision = if saw_hard_failure {
        ReleaseGateDecisionKind::Block
    } else if saw_insufficient || !blocking.is_empty() {
        ReleaseGateDecisionKind::InsufficientData
    } else {
        ReleaseGateDecisionKind::Pass
    };
    ReleaseGateDecision {
        schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
        decision,
        mode,
        blocking_reasons: blocking,
        behind_competitors: parsed.behind_competitors,
        invalidated_cells: Vec::new(),
        views: Vec::new(),
        standings: Vec::new(),
        baseline_established: None,
    }
}

fn check_summary_calibration(
    parsed: &SummaryGateInput,
    input_file: &Path,
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    if let Some(cfg) = &parsed.calibration {
        record_calibration_error(
            cfg.require_calibrated(),
            blocking,
            saw_insufficient,
            saw_hard_failure,
        );
    } else if let Some(rel) = &parsed.calibration_path {
        let base_dir = input_file.parent().unwrap_or_else(|| Path::new("."));
        let full = if rel.is_absolute() {
            rel.clone()
        } else {
            base_dir.join(rel)
        };
        record_calibration_error(
            load_calibrated_from_path(&full).map(|_| ()),
            blocking,
            saw_insufficient,
            saw_hard_failure,
        );
    } else {
        record_calibration_error(
            load_builtin_calibrated().map(|_| ()),
            blocking,
            saw_insufficient,
            saw_hard_failure,
        );
    }
}

fn check_summary_rows(
    first_party_rows: &[&SummaryRow],
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    let present_products: BTreeSet<&str> = first_party_rows
        .iter()
        .filter(|r| r.verified > 0)
        .map(|r| r.product.as_str())
        .collect();
    for req_product in default_required_products() {
        if !present_products.contains(req_product.as_str()) {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: req_product.clone(),
                family_or_capability: "coverage".to_owned(),
                kind: "missing_required_product".to_owned(),
                message: format!("required product `{req_product}` has no verified attempts"),
            });
        }
    }

    for row in first_party_rows {
        if row.false_success > 0 || row.failed > 0 || !row.gate_passed {
            *saw_hard_failure = true;
            blocking.push(BlockingReason {
                product: row.product.clone(),
                family_or_capability: row.family.clone(),
                kind: "correctness_failure".to_owned(),
                message: format!(
                    "row failed correctness gate (verified={}, false_success={}, failed={}, gate_passed={})",
                    row.verified, row.false_success, row.failed, row.gate_passed
                ),
            });
        } else if row.verified == 0 {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: row.product.clone(),
                family_or_capability: row.family.clone(),
                kind: "zero_verified_attempts".to_owned(),
                message: "row reported 0 verified attempts".to_owned(),
            });
        }
    }
}

/// Returns `Some(true)` if higher values are better, `Some(false)` if lower is better,
/// or `None` for an unknown metric name (fail-closed).
fn summary_metric_higher_is_better(metric: &str) -> Option<bool> {
    match metric {
        "pages_per_sec"
        | "verified_tasks_per_second"
        | "verified_pages_per_second"
        | "throughput"
        | "throughput_verified_per_sec" => Some(true),
        "task_p50_ms_verified"
        | "task_p95_ms_verified"
        | "task_p99_ms_verified"
        | "cpu_seconds_per_verified"
        | "ram_gb_seconds_per_verified"
        | "dollars_per_1000_verified"
        | "peak_memory_bytes"
        | "wall_ms" => Some(false),
        _ => None,
    }
}

fn check_summary_regressions(
    parsed: &SummaryGateInput,
    first_party_rows: &[&SummaryRow],
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    for claim in &parsed.claims {
        let Some(higher_is_better) = summary_metric_higher_is_better(&claim.primary_metric) else {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: claim.product.clone(),
                family_or_capability: claim.family.clone(),
                kind: "unknown_primary_metric".to_owned(),
                message: format!(
                    "unrecognized primary_metric `{}` cannot be evaluated safely",
                    claim.primary_metric
                ),
            });
            continue;
        };
        if !claim.delta_approved_by_owner {
            continue;
        }
        let cand = first_party_rows
            .iter()
            .find(|r| r.product == claim.product && r.family == claim.family)
            .and_then(|r| r.primary_metric_value);
        let prev = parsed
            .previous_release_rows
            .iter()
            .find(|r| !r.is_competitor && r.product == claim.product && r.family == claim.family)
            .and_then(|r| r.primary_metric_value);
        let (Some(c), Some(p)) = (cand, prev) else {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: claim.product.clone(),
                family_or_capability: claim.family.clone(),
                kind: "missing_claim_comparison_row".to_owned(),
                message: format!(
                    "claim for `{}` / `{}` is missing a candidate or previous-release row",
                    claim.product, claim.family
                ),
            });
            continue;
        };
        if p > 0.0 {
            let regressed = if higher_is_better {
                (p - c) / p > claim.delta
            } else {
                (c - p) / p > claim.delta
            };
            if regressed {
                *saw_hard_failure = true;
                blocking.push(BlockingReason {
                    product: claim.product.clone(),
                    family_or_capability: claim.family.clone(),
                    kind: "performance_regression".to_owned(),
                    message: format!(
                        "{} regressed from {p} to {c} beyond delta {:.1}%",
                        claim.primary_metric,
                        claim.delta * 100.0
                    ),
                });
            }
        }
    }
}
