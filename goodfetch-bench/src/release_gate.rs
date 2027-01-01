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
    CalibrationConfig, CalibrationConfigError, LiteralMarginBounds,
    ROPE_DELTA_THROUGHPUT_MEMORY_COST, load_builtin_calibrated, load_builtin_calibration,
    load_matching_calibration,
};
use crate::collie_actions::{ActionTaskOutcomeKind, ActionTrialVerdict};
use crate::competitor::default_workspace_root;
use crate::publish::{
    CellEligibilityKey, GitInspector, SystemGitInspector, rival_cell_comparable,
    rival_correctness_failed, validate_previous_builds, validate_release_plan,
};
use crate::stats::{
    ClaimsManifest, MIN_EXPLORATORY_BLOCKS, PairedStatsConfig, PairingError, PrimaryMetric,
    StandingComparison, StandingVerdict, audit_spider_http_claims_primary, compare_campaign_claims,
};
use crate::trial_schema::{InvalidationState, Layer3TrialRecord, parse_ndjson};
use crate::views::{
    CellThreePlusOneViews, ComputeRateCard, FeasibilityStatus, audit_trials_provenance, build_views,
};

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
    /// Predeclared claim to locate in the full Standings.
    pub claim_id: String,
    /// Exact rival workload, controls and build variant.
    pub cell: CellEligibilityKey,
    /// Candidate allocator used in this pair.
    pub candidate_allocator: Option<String>,
    /// Candidate build recorded on the Standing.
    pub candidate_build: Option<String>,
    /// Rival build recorded on the Standing.
    pub rival_build: Option<String>,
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
    /// Measured root cause (empty unless supplied by real diagnostics; never copies statistical prose).
    pub measured_cause: String,
    /// Optional statistical decision summary from paired-block Standings, kept strictly
    /// separate from [`Self::measured_cause`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statistical_reason: Option<String>,
    /// Planned next optimization cut.
    pub next_cut: String,
}

/// Non-blocking rival-only failure surfaced for auditability without vetoing a
/// Goodfetch Product release (`#4791`, ADR 0025).
///
/// A missed delivery counts against the completion floor. A correctness
/// failure disqualifies the affected cell regardless of completion rate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RivalFailureRow {
    /// Affected measurement. Family-wide recovery exclusions have no single cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<CellEligibilityKey>,
    /// Rival competitor arm identifier.
    pub competitor: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Machine-readable failure kind (for example `rival_zero_verified_attempts`,
    /// `rival_oracle_false_success`, `rival_delivery_failure`, `rival_trial_failure`, `rival_tool_failed`,
    /// `rival_reported_success_contradicted`, `rival_forced_dispatch_violation`).
    pub kind: String,
    /// Whether this cell remains eligible under the shared ranking rules.
    pub eligible_for_ranking: bool,
    /// Actionable human explanation.
    pub message: String,
}

/// Explicit owner-approved dated waiver authorizing one acknowledged
/// performance regression in `release-gate` (`#4704`, ADR 0025 / ADR 0140 R4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegressionWaiver {
    /// Goodfetch Product name (`collie` or `foxhound`).
    pub product: String,
    /// ADR 0025 family name covered by this waiver.
    pub family: String,
    /// Approving owner identity (must be non-empty).
    pub approved_by: String,
    /// UTC approval date (`YYYY-MM-DD`).
    pub approved_on: String,
    /// UTC expiry date (`YYYY-MM-DD`, must be `>= approved_on` and active on the evaluation date).
    pub expires_on: String,
    /// Actionable rationale / tracking issue reference for the acknowledged regression.
    pub reason: String,
}

/// Explicit owner-approved dated decision authorizing promotion when a valid,
/// complete, calibrated primary `@previous` Standing is `Inconclusive` and the
/// adverse end of its 95% confidence interval allows a loss strictly beyond
/// the metric's literal reference-relative margin (`#4791`, ADR 0025).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InconclusivePromotionDecision {
    /// Goodfetch Product name (`collie` or `foxhound`).
    pub product: String,
    /// ADR 0025 family name covered by this decision.
    pub family: String,
    /// Optional primary metric scope (`None` applies to any primary metric in `(product, family)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_metric: Option<PrimaryMetric>,
    /// Approving owner identity (must be non-empty).
    pub approved_by: String,
    /// UTC approval date (`YYYY-MM-DD`).
    pub approved_on: String,
    /// UTC expiry date (`YYYY-MM-DD`, must be `>= approved_on` and active on the evaluation date).
    pub expires_on: String,
    /// Actionable rationale / tracking issue reference explaining why promotion is justified.
    pub reason: String,
}

/// Returns `true` when the adverse (lower) 95% CI endpoint on the favorable log-ratio
/// scale allows a loss strictly beyond `rope_delta` under literal reference-relative
/// margins (`#4791`, ADR 0025).
///
/// At reference `100` and `5%` margin:
/// - Higher-is-better throughput: `91` (`ln(0.91)`) returns `true`; `95` (`ln(0.95)`) returns `false`.
/// - Lower-is-better cost: upper endpoint `> 105` (`ln(100 / upper) < -ln(1.05)`) returns `true`;
///   exactly `105` (`ln(100 / 105)`) returns `false`.
#[must_use]
pub fn adverse_ci_endpoint_requires_owner_decision(
    metric: PrimaryMetric,
    rope_delta: f64,
    ci95_log_low: f64,
) -> bool {
    LiteralMarginBounds::from_relative_margin(rope_delta, metric.higher_is_better())
        .adverse_endpoint_exceeds_loss_margin(ci95_log_low)
}

/// Returns `true` when a valid, complete primary `@previous` [`StandingComparison`]
/// has `StandingVerdict::Inconclusive` and its 95% CI adverse endpoint allows a loss
/// strictly beyond the metric's literal reference-relative margin (`#4791`, ADR 0025).
///
/// Never triggers for rival comparisons, non-inconclusive standings, invalidated evidence,
/// or under-powered block counts below `confirmatory_block_floor`.
#[must_use]
pub fn inconclusive_previous_requires_owner_decision(standing: &StandingComparison) -> bool {
    if standing.rival_arm.strip_suffix("@previous") != Some(standing.candidate_arm.as_str()) {
        return false;
    }
    if standing.verdict != StandingVerdict::Inconclusive
        || !standing.invalidation.is_valid()
        || standing.blocks_total < standing.confirmatory_block_floor
    {
        return false;
    }
    standing.ci95_log_low.is_some_and(|ci_low| {
        adverse_ci_endpoint_requires_owner_decision(
            standing.primary_metric,
            standing.rope_delta,
            ci_low,
        )
    })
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
    /// Release mode also checks the adjacent `.claims.json` plan when present.
    #[serde(default)]
    pub candidate_trials_path: Option<PathBuf>,
    /// Previous release raw Layer 3 NDJSON trials for regression gating.
    #[serde(default)]
    pub previous_release_trials: Vec<Layer3TrialRecord>,
    /// Optional path to previous release NDJSON trial file relative to input JSON.
    /// A named file must contain active comparative evidence in release mode.
    #[serde(default)]
    pub previous_release_trials_path: Option<PathBuf>,
    /// Pre-declared claims (must not be empty in `release` mode if supplied explicitly).
    #[serde(default)]
    pub claims: Vec<String>,
    /// Predeclared structured claims and planned-block manifest shared with `publish` (`#4787`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims_manifest: Option<ClaimsManifest>,
    /// Path to the predeclared plan relative to the input JSON file.
    /// An inline copy, when supplied, must agree with this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims_manifest_path: Option<PathBuf>,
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
    /// Explicit owner-approved dated waivers permitting acknowledged regressions (`#4704`).
    #[serde(default)]
    pub regression_waivers: Vec<RegressionWaiver>,
    /// Explicit owner-approved dated decisions authorizing promotion on an inconclusive
    /// primary `@previous` Standing whose adverse 95% CI endpoint exceeds the literal margin (`#4791`).
    #[serde(default)]
    pub inconclusive_promotion_decisions: Vec<InconclusivePromotionDecision>,
    /// Optional deterministic UTC evaluation date (`YYYY-MM-DD`) used to evaluate
    /// waiver expiry; defaults to today's UTC date when omitted.
    #[serde(default)]
    pub evaluated_on: Option<String>,
}

fn default_required_products() -> Vec<String> {
    vec!["collie".to_owned(), "foxhound".to_owned()]
}

fn default_rope_delta() -> f64 {
    load_builtin_calibration().rope_delta
}

/// Baseline 0 summary for verified Goodfetch Products after a full release
/// check with no prior release trials (`#4179`).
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
    /// Non-blocking rival-only failures and their effect on ranking eligibility
    /// (`#4791`, ADR 0025).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rival_failures: Vec<RivalFailureRow>,
    /// Invalidated cells discovered and propagated.
    pub invalidated_cells: Vec<String>,
    /// Computed ADR 0025 3+1 views for candidate trials.
    pub views: Vec<CellThreePlusOneViews>,
    /// Paired-block Standings computed across candidate vs rival / previous release arms.
    pub standings: Vec<StandingComparison>,
    /// Populated when `decision == Pass` on an initial Baseline 0 dataset with no prior release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_established: Option<BaselineEstablishedSummary>,
    /// Per-trial independent action witness outcomes preserving responsible arm,
    /// separated refusals, expected successes, tool failures, contradicted
    /// successes, and invalid observations (`#4779`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_outcomes: Vec<ActionTrialVerdict>,
}

/// Evaluates `release-gate` from a file or directory path, failing closed on any
/// missing file, empty directory, parse error, missing product/family, or invalidation.
#[must_use]
pub fn evaluate_release_gate_path(path: &Path, mode: ReleaseGateMode) -> ReleaseGateDecision {
    evaluate_release_gate_path_with_git(path, mode, &default_workspace_root(), &SystemGitInspector)
}

/// Resolves campaign files relative to the input and measured adapter
/// capabilities from the supplied source repository, even for an archived run.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "path-based release-gate loader validates file existence, summary/trial formats, and calibration fail-closed"
)]
pub fn evaluate_release_gate_path_with_git(
    path: &Path,
    mode: ReleaseGateMode,
    repo_root: &Path,
    git: &dyn GitInspector,
) -> ReleaseGateDecision {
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

    // Summary-row release-gate input format (`ci/release/rc-benchmark.sh` & ADR 0025),
    // used ONLY when no raw candidate trials are supplied (if raw trials exist,
    // rebuild strictly from raw trials and ignore any derived summary; #4787).
    if let Ok(raw_value) = serde_json::from_str::<serde_json::Value>(&raw)
        && raw_value.get("candidate_rows").is_some()
        && raw_value.get("candidate_trials").is_none()
        && raw_value.get("candidate_trials_path").is_none()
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
                rival_failures: Vec::new(),
                invalidated_cells: Vec::new(),
                views: Vec::new(),
                standings: Vec::new(),
                baseline_established: None,
                action_outcomes: Vec::new(),
            };
        }
    };

    let base_dir = input_file.parent().unwrap_or_else(|| Path::new("."));
    if mode == ReleaseGateMode::Release
        && let Some(rel) = input.calibration_path.take()
    {
        match load_calibrated_relative(base_dir, &rel, input.calibration.as_ref(), mode) {
            Ok(cfg) => input.calibration = Some(cfg),
            Err(decision) => return *decision,
        }
    }
    let mut plans = BTreeSet::new();
    if let Some(rel) = input.claims_manifest_path.take() {
        plans.insert(base_dir.join(rel));
    }
    let explicit_plan = !plans.is_empty() || input.claims_manifest.is_some();
    if let Some(rel) = input.candidate_trials_path.take() {
        let full = base_dir.join(rel);
        // Candidate files and their pre-run plan travel together. An
        // additional copy is an assertion of identity, never an override.
        if mode == ReleaseGateMode::Release {
            let plan = full.with_extension("claims.json");
            let absent = plan
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if explicit_plan || !absent {
                plans.insert(plan);
            }
        }
        match load_ndjson_file(&full) {
            Ok(mut rows) => input.candidate_trials.append(&mut rows),
            Err(msg) => return fail_closed_insufficient(mode, "missing_candidate_trials", msg),
        }
    }
    if let Some(rel) = input.previous_release_trials_path.take() {
        let full = base_dir.join(rel);
        match load_ndjson_file(&full) {
            Ok(rows) if mode == ReleaseGateMode::Release && !has_previous_evidence(&rows) => {
                return fail_closed_insufficient(
                    mode,
                    "missing_previous_trials",
                    format!("no active comparison trials in `{}`", full.display()),
                );
            }
            Ok(mut rows) => input.previous_release_trials.append(&mut rows),
            Err(msg) => return fail_closed_insufficient(mode, "missing_previous_trials", msg),
        }
    }
    for full in plans {
        match load_claims_manifest_file(&full) {
            Ok(manifest)
                if input
                    .claims_manifest
                    .as_ref()
                    .is_some_and(|p| p != &manifest) =>
            {
                return fail_closed_failed(
                    mode,
                    "invalid_claims_manifest",
                    format!("claims manifest differs from {}", full.display()),
                );
            }
            // Standalone baselines write an empty plan. External arms or
            // previous releases still require a nonempty comparison below.
            Ok(manifest) if !explicit_plan && manifest == ClaimsManifest::default() => {}
            Ok(manifest) => input.claims_manifest = Some(manifest),
            Err(msg) => return fail_closed_insufficient(mode, "missing_claims_manifest", msg),
        }
    }

    evaluate_release_gate_input_with_git(&input, mode, repo_root, git)
}

fn has_previous_evidence(rows: &[Layer3TrialRecord]) -> bool {
    rows.iter()
        .any(|row| row.is_active() && !row.is_descriptive())
}

/// Evaluates `release-gate` over an in-memory [`ReleaseGateInput`].
#[must_use]
pub fn evaluate_release_gate_input(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
) -> ReleaseGateDecision {
    evaluate_release_gate_in_workspace(input, mode, &default_workspace_root())
}

pub(crate) fn evaluate_release_gate_in_workspace(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
    repo_root: &Path,
) -> ReleaseGateDecision {
    evaluate_release_gate_input_with_git(input, mode, repo_root, &SystemGitInspector)
}

/// Evaluates in-memory trials using the measured commits in the supplied
/// repository. An unavailable adapter cannot establish a Standing.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "release-gate input evaluator keeps required-product/claim/trial guards, view aggregation, invalidation, standings, and baseline_established summary cohesive"
)]
pub fn evaluate_release_gate_input_with_git(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
    repo_root: &Path,
    git: &dyn GitInspector,
) -> ReleaseGateDecision {
    if mode == ReleaseGateMode::Release
        && (input.calibration_path.is_some()
            || input.rope_delta.to_bits() != ROPE_DELTA_THROUGHPUT_MEMORY_COST.to_bits())
    {
        return fail_closed_failed(
            mode,
            "invalid_calibration_config",
            "release requires resolved calibration and the fixed 5% comparative margin".to_owned(),
        );
    }
    if input.claims_manifest_path.is_some()
        || input.candidate_trials_path.is_some()
        || input.previous_release_trials_path.is_some()
    {
        return fail_closed_failed(
            mode,
            "invalid_claims_manifest",
            "use the path-based release gate to resolve external trials and claims manifests"
                .to_owned(),
        );
    }
    let mut blocking = Vec::new();
    let mut behind_competitors = Vec::new();
    let mut rival_failures = Vec::new();
    let mut invalidated_cells = Vec::new();
    let mut saw_insufficient = false;
    let mut saw_hard_failure = false;

    let evaluated_on = resolve_evaluation_date(
        input.evaluated_on.as_deref(),
        &mut blocking,
        &mut saw_hard_failure,
    );

    let calibration_ok = if mode == ReleaseGateMode::Release {
        let calibration_check = match &input.calibration {
            Some(cfg) => cfg.require_calibrated(),
            None => load_builtin_calibrated().map(|_| ()),
        };
        let ok = calibration_check.is_ok();
        record_calibration_error(
            calibration_check,
            &mut blocking,
            &mut saw_insufficient,
            &mut saw_hard_failure,
        );
        ok
    } else if let Some(cfg) = &input.calibration {
        let check = cfg.validate();
        let ok = check.is_ok();
        record_calibration_error(
            check,
            &mut blocking,
            &mut saw_insufficient,
            &mut saw_hard_failure,
        );
        ok
    } else {
        true
    };

    // Patch correctness can target a third-party tool. In a release,
    // required_products also controls classification of rivals and losses.
    if mode == ReleaseGateMode::Release
        && let Some(product) = input
            .required_products
            .iter()
            .find(|p| !crate::types::is_first_party_arm_name(p))
    {
        return fail_closed_failed(
            mode,
            "invalid_required_product",
            format!("`{product}` is not a Goodfetch Product"),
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

    if mode == ReleaseGateMode::Release
        && input.claims.is_empty()
        && input.claims_manifest.is_none()
    {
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
        .filter(|r| r.is_active() && !r.is_descriptive())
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

    let active_previous = has_previous_evidence(&input.previous_release_trials);
    if mode == ReleaseGateMode::Release
        && !input.previous_release_trials.is_empty()
        && !active_previous
    {
        return fail_closed_insufficient(
            mode,
            "missing_previous_trials",
            "no active comparison trials in previous_release_trials".to_owned(),
        );
    }

    for trials in [&input.candidate_trials, &input.previous_release_trials] {
        if let Err(error) = crate::trial_schema::validate_history(trials) {
            return fail_closed_failed(mode, "invalid_trial_history", error.to_string());
        }
    }
    if mode == ReleaseGateMode::Release {
        let historical = input
            .candidate_trials
            .iter()
            .filter(|row| row.key.arm.ends_with("@previous"))
            .chain(&input.previous_release_trials);
        if let Err(message) = crate::publish::validate_previous_campaigns(historical) {
            return fail_closed_failed(mode, "ambiguous_previous_campaign", message);
        }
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
                rival_failures,
                invalidated_cells,
                views: Vec::new(),
                standings: Vec::new(),
                baseline_established: None,
                action_outcomes: Vec::new(),
            };
        }
    };
    let previous_views = if input.previous_release_trials.is_empty() {
        Vec::new()
    } else {
        match build_views(&input.previous_release_trials, &input.rate_card) {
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
                        message: format!("previous_release_trials view aggregation failed: {err}"),
                    }],
                    behind_competitors,
                    rival_failures,
                    invalidated_cells,
                    views,
                    standings: Vec::new(),
                    baseline_established: None,
                    action_outcomes: Vec::new(),
                };
            }
        }
    };

    check_invalidations_and_correctness(
        input,
        &views,
        &previous_views,
        &mut blocking,
        &mut rival_failures,
        &mut invalidated_cells,
        &mut saw_insufficient,
        &mut saw_hard_failure,
    );
    let prepared = prepare_previous_trials(
        input,
        &mut blocking,
        &mut saw_insufficient,
        &mut saw_hard_failure,
    );
    let provenance_audit = &prepared.provenance;
    if mode == ReleaseGateMode::Release
        && let Some(violation) = provenance_audit.violations.iter().find(|violation| {
            violation.kind == crate::types::ProvenanceViolationKind::ExecutionClass
        })
    {
        return fail_closed_failed(
            mode,
            "provenance_execution_class",
            violation.message.clone(),
        );
    }
    for violation in &provenance_audit.violations {
        saw_hard_failure = true;
        blocking.push(BlockingReason {
            product: violation.arm.clone(),
            family_or_capability: violation.family.clone(),
            kind: format!("provenance_{}", violation.kind.label()),
            message: violation.message.clone(),
        });
    }
    for excl in &provenance_audit.excluded_tools {
        if is_rival_arm(input, &excl.arm) {
            rival_failures.push(RivalFailureRow {
                cell: None,
                competitor: excl.arm.clone(),
                family: excl.family.clone(),
                kind: "rival_lacking_required_recovery".to_owned(),
                eligible_for_ranking: false,
                message: format!(
                    "rival `{}` excluded from comparative ranking on `{}`: lacks required recovery `{}` ({})",
                    excl.arm, excl.family, excl.required, excl.reason
                ),
            });
        }
    }
    let action_outcomes = check_action_witness_outcomes(
        input,
        mode,
        &mut blocking,
        &mut rival_failures,
        &mut saw_insufficient,
        &mut saw_hard_failure,
    );
    check_required_coverage(input, &views, mode, &mut blocking, &mut saw_insufficient);

    let comparable_rivals = assess_rival_cells(
        input,
        &views,
        &provenance_audit.excluded_tools,
        &mut rival_failures,
    );
    let mut regression_sink = RegressionEvalSink {
        repo_root,
        git,
        comparable_rivals: &comparable_rivals,
        blocking: &mut blocking,
        behind_competitors: &mut behind_competitors,
        saw_insufficient: &mut saw_insufficient,
        saw_hard_failure: &mut saw_hard_failure,
    };
    let standings = evaluate_standings_and_regressions(
        input,
        mode,
        calibration_ok && invalidated_cells.is_empty(),
        evaluated_on,
        &prepared,
        &mut regression_sink,
    );

    let decision = if saw_hard_failure {
        ReleaseGateDecisionKind::Failed
    } else if saw_insufficient || !blocking.is_empty() {
        ReleaseGateDecisionKind::InsufficientData
    } else {
        ReleaseGateDecisionKind::Pass
    };

    let has_previous_trials = active_previous
        || active_candidates
            .iter()
            .any(|r| r.key.arm.ends_with("@previous"));
    let baseline_established = (mode == ReleaseGateMode::Release
        && decision == ReleaseGateDecisionKind::Pass
        && !has_previous_trials)
        .then(|| build_baseline_established(input, &views, &active_candidates));

    ReleaseGateDecision {
        schema_version: RELEASE_GATE_SCHEMA_VERSION.to_owned(),
        decision,
        mode,
        blocking_reasons: blocking,
        behind_competitors,
        rival_failures,
        invalidated_cells,
        views,
        standings,
        baseline_established,
        action_outcomes,
    }
}

fn verified_candidate_cells<'a>(
    input: &'a ReleaseGateInput,
    views: &'a [CellThreePlusOneViews],
) -> impl Iterator<Item = &'a CellThreePlusOneViews> {
    views.iter().filter(|view| {
        !view.is_descriptive()
            && view.view1_raw.verified_results > 0
            && view.invalidation.is_valid()
            && !is_rival_arm(input, &view.arm)
            && !view.arm.ends_with("@previous")
    })
}

fn build_baseline_established(
    input: &ReleaseGateInput,
    views: &[CellThreePlusOneViews],
    active_candidates: &[&Layer3TrialRecord],
) -> BaselineEstablishedSummary {
    let mut products = BTreeSet::new();
    let mut families = BTreeSet::new();
    let mut verified_cells = 0usize;
    for view in verified_candidate_cells(input, views) {
        products.insert(view.product.clone());
        families.insert(view.family.clone());
        verified_cells += 1;
    }
    BaselineEstablishedSummary {
        candidate_version: input.candidate_version.clone(),
        products: products.into_iter().collect(),
        families: families.into_iter().collect(),
        verified_cells,
        total_active_trials: active_candidates
            .iter()
            .filter(|row| crate::types::is_first_party_arm_name(&row.key.arm))
            .count(),
    }
}

fn is_rival_arm(input: &ReleaseGateInput, arm: &str) -> bool {
    !crate::types::is_first_party_arm_name(arm)
        && !arm.ends_with("@previous")
        && !input.required_products.iter().any(|p| p == arm)
}

#[expect(
    clippy::too_many_arguments,
    reason = "invalidation and correctness checker keeps candidate and @previous views cohesive in one pass"
)]
fn check_invalidations_and_correctness(
    input: &ReleaseGateInput,
    views: &[CellThreePlusOneViews],
    previous_views: &[CellThreePlusOneViews],
    blocking: &mut Vec<BlockingReason>,
    rival_failures: &mut Vec<RivalFailureRow>,
    invalidated_cells: &mut Vec<String>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    let mut any_raw_invalidated = false;
    for trial in input
        .candidate_trials
        .iter()
        .chain(input.previous_release_trials.iter())
        .filter(|r| r.invalidates_campaign())
    {
        any_raw_invalidated |= !trial.invalidation.is_valid();
        // Comparative view invalidations are recorded below. A live child
        // or a contaminated diagnostic can also compromise unrelated cells.
        let (kind, message) = if trial.surviving_children != 0 {
            *saw_hard_failure = true;
            (
                "surviving_children",
                format!(
                    "trial `{}` left {} running descendants",
                    trial.key.attempt_id, trial.surviving_children
                ),
            )
        } else if trial.is_descriptive() {
            *saw_insufficient = true;
            (
                trial.invalidation.label(),
                trial.invalidation.reason().unwrap_or_default().to_owned(),
            )
        } else {
            continue;
        };
        invalidated_cells.push(format!(
            "{}:{}:{}:c{}",
            trial.product, trial.family, trial.key.arm, trial.key.concurrency
        ));
        blocking.push(BlockingReason {
            product: trial.product.clone(),
            family_or_capability: trial.family.clone(),
            kind: kind.to_owned(),
            message,
        });
    }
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

    for view in views
        .iter()
        .chain(previous_views)
        .filter(|v| !v.is_descriptive())
    {
        record_view_invalidation_and_counts(
            input,
            view,
            blocking,
            rival_failures,
            invalidated_cells,
            saw_insufficient,
            saw_hard_failure,
        );
    }

    check_first_party_trial_correctness(input, blocking, saw_hard_failure);
}

fn record_view_invalidation_and_counts(
    input: &ReleaseGateInput,
    view: &CellThreePlusOneViews,
    blocking: &mut Vec<BlockingReason>,
    rival_failures: &mut Vec<RivalFailureRow>,
    invalidated_cells: &mut Vec<String>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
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

    let is_rival = is_rival_arm(input, &view.arm);
    if view.view1_raw.verified_results == 0 {
        if is_rival {
            rival_failures.push(RivalFailureRow {
                cell: Some(CellEligibilityKey::from_cell(view)),
                competitor: view.arm.clone(),
                family: view.family.clone(),
                kind: "rival_zero_verified_attempts".to_owned(),
                eligible_for_ranking: false,
                message: format!(
                    "rival `{}` reported 0 verified results across {} block(s); removed from ranking eligibility without vetoing Goodfetch",
                    view.arm, view.blocks_total
                ),
            });
        } else {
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
    }

    if view.view1_raw.false_success_count > 0 {
        if is_rival {
            rival_failures.push(RivalFailureRow {
                cell: Some(CellEligibilityKey::from_cell(view)),
                competitor: view.arm.clone(),
                family: view.family.clone(),
                kind: "rival_oracle_false_success".to_owned(),
                eligible_for_ranking: false,
                message: format!(
                    "rival `{}` had {} false-success count(s) refuted by the independent oracle; removed from ranking eligibility without vetoing Goodfetch",
                    view.arm, view.view1_raw.false_success_count
                ),
            });
        } else {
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

fn check_first_party_trial_correctness(
    input: &ReleaseGateInput,
    blocking: &mut Vec<BlockingReason>,
    saw_hard_failure: &mut bool,
) {
    // Product correctness is independent of the completion floor.
    let mut correctness_failures: BTreeMap<(&str, &str, &str), usize> = BTreeMap::new();
    for rec in input
        .candidate_trials
        .iter()
        .chain(input.previous_release_trials.iter())
    {
        if !rec.is_active() || rec.is_descriptive() {
            continue;
        }
        let base_arm = rec
            .key
            .arm
            .strip_suffix("@previous")
            .unwrap_or(rec.key.arm.as_str());
        if crate::types::is_first_party_arm_name(base_arm)
            && (rec.has_work_mismatch()
                || rec.has_oracle_failure()
                || !rec.witness_eligibility.is_eligible()
                || rec.surviving_children > 0)
        {
            *correctness_failures
                .entry((
                    rec.product.as_str(),
                    rec.family.as_str(),
                    rec.key.arm.as_str(),
                ))
                .or_default() += 1;
        }
    }
    for ((product, family, arm), count) in correctness_failures {
        *saw_hard_failure = true;
        blocking.push(BlockingReason {
            product: product.to_owned(),
            family_or_capability: family.to_owned(),
            kind: "product_correctness_failure".to_owned(),
            message: format!(
                "arm `{arm}` failed correctness (`same_work_ok`/`oracle_ok`/witness eligibility) on {count} active trial(s); correctness failures remain blocking regardless of feasibility rate"
            ),
        });
    }
}

fn assess_rival_cells(
    input: &ReleaseGateInput,
    views: &[CellThreePlusOneViews],
    excluded: &[crate::types::ExcludedRecoveryTool],
    rival_failures: &mut Vec<RivalFailureRow>,
) -> BTreeMap<CellEligibilityKey, FeasibilityStatus> {
    let mut failures = BTreeMap::<(CellEligibilityKey, bool), usize>::new();
    let mut incorrect = BTreeSet::new();
    for row in &input.candidate_trials {
        if !row.is_active() || row.is_descriptive() || !is_rival_arm(input, &row.key.arm) {
            continue;
        }
        let correctness = rival_correctness_failed(row);
        if correctness || row.is_failed_or_disqualified() {
            let cell = CellEligibilityKey::from_trial(row);
            if correctness {
                incorrect.insert(cell.clone());
            }
            *failures.entry((cell, correctness)).or_default() += 1;
        }
    }

    // ADR 0025 limits the 95% floor to the frontier. The paired Standing
    // decides superiority, including when both arms have equal missed delivery.
    let comparable: BTreeMap<_, _> = views
        .iter()
        .filter(|cell| {
            is_rival_arm(input, &cell.arm) && rival_cell_comparable(cell, excluded, &incorrect)
        })
        .map(|cell| (CellEligibilityKey::from_cell(cell), cell.feasibility))
        .collect();
    for ((cell, correctness), count) in failures {
        let (kind, detail) = if correctness {
            ("rival_trial_failure", "failed verification")
        } else {
            ("rival_delivery_failure", "missed delivery")
        };
        rival_failures.push(RivalFailureRow {
            competitor: cell.arm.clone(),
            family: cell.family.clone(),
            eligible_for_ranking: comparable.get(&cell) == Some(&FeasibilityStatus::MeetsFloor),
            kind: kind.to_owned(),
            message: format!(
                "rival `{}` {detail} on {count} active trial(s) of `{}`",
                cell.arm, cell.family
            ),
            cell: Some(cell),
        });
    }
    comparable
}

struct ActionGateSink<'a> {
    blocking: &'a mut Vec<BlockingReason>,
    rival_failures: &'a mut Vec<RivalFailureRow>,
    saw_insufficient: &'a mut bool,
    saw_hard_failure: &'a mut bool,
}

impl ActionGateSink<'_> {
    fn push_failure(
        &mut self,
        is_rival: bool,
        rec: &Layer3TrialRecord,
        arm: &str,
        kinds: (&str, &str),
        detail: String,
    ) {
        let (first_party_kind, rival_kind) = kinds;
        if is_rival {
            self.rival_failures.push(RivalFailureRow {
                cell: Some(CellEligibilityKey::from_trial(rec)),
                competitor: arm.to_owned(),
                family: rec.family.clone(),
                kind: rival_kind.to_owned(),
                eligible_for_ranking: false,
                message: format!(
                    "{detail}; removed from ranking eligibility without vetoing Goodfetch"
                ),
            });
        } else {
            *self.saw_hard_failure = true;
            self.blocking.push(BlockingReason {
                product: rec.product.clone(),
                family_or_capability: rec.family.clone(),
                kind: first_party_kind.to_owned(),
                message: detail,
            });
        }
    }

    fn evaluate_trial(
        &mut self,
        is_rival: bool,
        rec: &Layer3TrialRecord,
        verdict: &ActionTrialVerdict,
    ) {
        if verdict.totals.invalid_observation > 0 || !verdict.totals.reconciles_to_plan() {
            *self.saw_insufficient = true;
            let tasks: Vec<&str> = verdict
                .task_outcomes
                .iter()
                .filter(|o| o.kind == ActionTaskOutcomeKind::InvalidObservation)
                .map(|o| o.task.as_str())
                .collect();
            self.blocking.push(BlockingReason {
                product: rec.product.clone(),
                family_or_capability: rec.family.clone(),
                kind: "action_invalid_observation".to_owned(),
                message: format!(
                    "arm `{}` had {} invalid action witness observation(s) (accounted {}/{} planned tasks; tasks: {})",
                    verdict.arm,
                    verdict.totals.invalid_observation,
                    verdict.totals.accounted_tasks(),
                    verdict.totals.planned_tasks,
                    if tasks.is_empty() {
                        "<plan-mismatch>".to_owned()
                    } else {
                        tasks.join(", ")
                    }
                ),
            });
        }
        if !verdict.forced_dispatch_contract_ok {
            let guarantees: Vec<&str> = verdict
                .forced_violations
                .iter()
                .map(|v| v.guarantee.label())
                .collect();
            self.push_failure(
                is_rival,
                rec,
                &verdict.arm,
                (
                    "forced_dispatch_contract_violation",
                    "rival_forced_dispatch_violation",
                ),
                format!(
                    "arm `{}` violated forced-dispatch guarantee(s): {}",
                    verdict.arm,
                    guarantees.join(", ")
                ),
            );
        }
        if verdict.totals.reported_success_contradicted_by_site > 0 {
            let tasks: Vec<&str> = verdict
                .task_outcomes
                .iter()
                .filter(|o| o.kind == ActionTaskOutcomeKind::ReportedSuccessContradictedBySite)
                .map(|o| o.task.as_str())
                .collect();
            self.push_failure(
                is_rival,
                rec,
                &verdict.arm,
                (
                    "action_reported_success_contradicted",
                    "rival_reported_success_contradicted",
                ),
                format!(
                    "arm `{}` had {} reported success(es) contradicted by site ({} forced without intended effect; tasks: {})",
                    verdict.arm,
                    verdict.totals.reported_success_contradicted_by_site,
                    verdict.totals.forced_dispatch_without_intended_effect,
                    tasks.join(", ")
                ),
            );
        }
        if verdict.totals.tool_failed > 0 {
            let tasks: Vec<&str> = verdict
                .task_outcomes
                .iter()
                .filter(|o| o.kind == ActionTaskOutcomeKind::ToolFailed)
                .map(|o| o.task.as_str())
                .collect();
            self.push_failure(
                is_rival,
                rec,
                &verdict.arm,
                ("action_tool_failed", "rival_tool_failed"),
                format!(
                    "arm `{}` failed {} action task(s) (tasks: {})",
                    verdict.arm,
                    verdict.totals.tool_failed,
                    tasks.join(", ")
                ),
            );
        }
    }
}

fn check_action_witness_outcomes(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
    blocking: &mut Vec<BlockingReason>,
    rival_failures: &mut Vec<RivalFailureRow>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) -> Vec<ActionTrialVerdict> {
    let mut sink = ActionGateSink {
        blocking,
        rival_failures,
        saw_insufficient,
        saw_hard_failure,
    };
    let mut collected = Vec::new();
    // Keep diagnostics visible. Explicit correctness-only checks also
    // evaluate their action verdicts independently of speed comparisons.
    for rec in input
        .candidate_trials
        .iter()
        .chain(&input.previous_release_trials)
        .filter(|r| r.is_active() && !r.is_descriptive_site_ledger())
    {
        let Some(verdict) = rec.action_witness.as_ref() else {
            continue;
        };
        collected.push(verdict.clone());
        if mode == ReleaseGateMode::PatchCorrectnessOnly || !rec.is_descriptive() {
            sink.evaluate_trial(is_rival_arm(input, &rec.key.arm), rec, verdict);
        }
    }
    collected
}

fn calibrated_block_floor(input: &ReleaseGateInput) -> usize {
    let blocks = input
        .calibration
        .as_ref()
        .map_or_else(|| load_builtin_calibration().blocks, |cal| cal.blocks);
    usize::try_from(blocks)
        .unwrap_or(usize::MAX)
        .max(MIN_EXPLORATORY_BLOCKS)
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

    for view in verified_candidate_cells(input, views) {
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
                    let required_blocks = calibrated_block_floor(input);
                    if blocks < required_blocks {
                        *saw_insufficient = true;
                        blocking.push(BlockingReason {
                            product: req_product.clone(),
                            family_or_capability: fam.clone(),
                            kind: "insufficient_blocks".to_owned(),
                            message: format!(
                                "family `{fam}` has {blocks} completed blocks (< {required_blocks} minimum)"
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PrevCellMatchKey<'a> {
    base_arm: &'a str,
    family: &'a str,
    lifecycle: crate::competitor::LifecycleKind,
    workload_digest: &'a str,
    workload_size: Option<u64>,
    compile_axis: crate::competitor::CompileAxis,
    guarantee_axis: crate::competitor::GuaranteeAxis,
    settings_profile: Option<&'a str>,
    concurrency: u32,
}

fn prev_cell_match_key<'a>(rec: &'a Layer3TrialRecord, base_arm: &'a str) -> PrevCellMatchKey<'a> {
    PrevCellMatchKey {
        base_arm,
        family: rec.family.as_str(),
        lifecycle: rec.lifecycle,
        workload_digest: rec.key.workload_digest.as_str(),
        workload_size: rec.key.workload_size,
        compile_axis: rec.key.compile_axis,
        guarantee_axis: rec.key.guarantee_axis,
        settings_profile: rec.key.settings_profile.as_deref(),
        concurrency: rec.key.concurrency,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PreviousCellKey {
    campaign: String,
    host_hard_hash: String,
    base_arm: String,
    family: String,
    lifecycle: crate::competitor::LifecycleKind,
    workload_digest: String,
    workload_size: Option<u64>,
    compile_axis: crate::competitor::CompileAxis,
    guarantee_axis: crate::competitor::GuaranteeAxis,
    settings_profile: Option<String>,
    concurrency: u32,
}

impl PreviousCellKey {
    fn from_match_key(mk: PrevCellMatchKey<'_>, campaign: &str, host_hard_hash: &str) -> Self {
        Self {
            campaign: campaign.to_owned(),
            host_hard_hash: host_hard_hash.to_owned(),
            base_arm: mk.base_arm.to_owned(),
            family: mk.family.to_owned(),
            lifecycle: mk.lifecycle,
            workload_digest: mk.workload_digest.to_owned(),
            workload_size: mk.workload_size,
            compile_axis: mk.compile_axis,
            guarantee_axis: mk.guarantee_axis,
            settings_profile: mk.settings_profile.map(str::to_owned),
            concurrency: mk.concurrency,
        }
    }

    fn from_standing(st: &StandingComparison) -> Self {
        Self {
            campaign: st.campaign.clone(),
            host_hard_hash: st.host_hard_hash.clone(),
            base_arm: st.candidate_arm.clone(),
            family: st.family.clone(),
            lifecycle: st.lifecycle,
            workload_digest: st.workload_digest.clone(),
            workload_size: st.workload_size,
            compile_axis: st.compile_axis,
            guarantee_axis: st.guarantee_axis,
            settings_profile: st.settings_profile.clone(),
            concurrency: st.concurrency,
        }
    }
}

fn is_required_product_family(input: &ReleaseGateInput, product: &str, family: &str) -> bool {
    input.required_products.iter().any(|p| p == product)
        && input
            .required_families
            .get(product)
            .is_some_and(|families| families.iter().any(|f| f == family))
}

struct PreparedPreviousTrials {
    combined: Vec<Layer3TrialRecord>,
    provenance: crate::types::ProvenanceAudit,
    has_previous: bool,
    expected_blocks_by_cell: BTreeMap<PreviousCellKey, usize>,
    flagged_pair_cells: BTreeSet<PreviousCellKey>,
}

#[expect(
    clippy::too_many_lines,
    reason = "fail-closed @previous pairing validates same-campaign and identical-host cross-campaign eligibility and block-level completeness in one pass"
)]
fn prepare_previous_trials(
    input: &ReleaseGateInput,
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) -> PreparedPreviousTrials {
    type CandCellMap<'a> =
        BTreeMap<PrevCellMatchKey<'a>, BTreeMap<(&'a str, &'a str), BTreeSet<u32>>>;

    let mut cand_cells: CandCellMap<'_> = BTreeMap::new();
    let mut cand_hosts_by_arm_family: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    let mut combined =
        Vec::with_capacity(input.candidate_trials.len() + input.previous_release_trials.len());
    let mut inline_previous: Vec<&Layer3TrialRecord> = Vec::new();

    for rec in &input.candidate_trials {
        if rec.is_descriptive() {
            continue;
        }
        if rec.is_active() && rec.key.arm.ends_with("@previous") {
            inline_previous.push(rec);
            continue;
        }
        if rec.is_active() {
            let mk = prev_cell_match_key(rec, rec.key.arm.as_str());
            cand_cells
                .entry(mk)
                .or_default()
                .entry((rec.key.campaign.as_str(), rec.key.host_id.as_str()))
                .or_default()
                .insert(rec.key.block);
            cand_hosts_by_arm_family
                .entry((rec.key.arm.as_str(), rec.family.as_str()))
                .or_default()
                .insert(rec.key.host_id.as_str());
        }
        combined.push(rec.clone());
    }

    let external_previous: Vec<&Layer3TrialRecord> = input
        .previous_release_trials
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive())
        .collect();
    let has_previous = !inline_previous.is_empty() || !external_previous.is_empty();

    let mut seen_errors: BTreeSet<(String, String, &'static str)> = BTreeSet::new();
    let mut push_unique = |product: &str,
                           family: &str,
                           kind: &'static str,
                           message: String,
                           hard: bool,
                           blocking: &mut Vec<BlockingReason>,
                           saw_insufficient: &mut bool,
                           saw_hard_failure: &mut bool| {
        if seen_errors.insert((product.to_owned(), family.to_owned(), kind)) {
            if hard {
                *saw_hard_failure = true;
            } else {
                *saw_insufficient = true;
            }
            blocking.push(BlockingReason {
                product: product.to_owned(),
                family_or_capability: family.to_owned(),
                kind: kind.to_owned(),
                message,
            });
        }
    };

    let mut matched_prev_blocks: BTreeMap<(PrevCellMatchKey<'_>, String, String), BTreeSet<u32>> =
        BTreeMap::new();
    let mut unmatched = Vec::new();

    for prev in inline_previous.into_iter().chain(external_previous) {
        let base_arm = prev
            .key
            .arm
            .strip_suffix("@previous")
            .unwrap_or(prev.key.arm.as_str());
        let mk = prev_cell_match_key(prev, base_arm);
        let prev_host = prev.key.host_id.trim();

        let Some(cand_entries) = cand_cells.get(&mk) else {
            unmatched.push(prev);
            if let Some(cand_hosts) =
                cand_hosts_by_arm_family.get(&(base_arm, prev.family.as_str()))
                && (prev_host.is_empty() || !cand_hosts.contains(prev_host))
            {
                push_unique(
                    base_arm,
                    &prev.family,
                    "mismatched_previous_host_identity",
                    format!(
                        "@previous trials for `{base_arm}:{}` ran on host `{prev_host}`, which does not match candidate HostIdentityHard {cand_hosts:?}",
                        prev.family
                    ),
                    true,
                    blocking,
                    saw_insufficient,
                    saw_hard_failure,
                );
            } else {
                push_unique(
                    base_arm,
                    &prev.family,
                    "missing_previous_pair",
                    format!(
                        "@previous trials for `{base_arm}:{}` (lifecycle={}, concurrency={}) have no matching candidate cell",
                        prev.family,
                        prev.lifecycle.label(),
                        prev.key.concurrency
                    ),
                    false,
                    blocking,
                    saw_insufficient,
                    saw_hard_failure,
                );
            }
            continue;
        };

        // 1. Prefer same-campaign interleaved match; cross-campaign pairing is permitted
        // ONLY when HostIdentityHard SHA-256 matches identically.
        let same_campaign: Vec<(&str, &str)> = cand_entries
            .keys()
            .copied()
            .filter(|&(camp, _)| camp == prev.key.campaign)
            .collect();
        let resolved_target: Option<(String, String)> = if same_campaign.is_empty() {
            let same_host: Vec<(&str, &str)> = cand_entries
                .keys()
                .copied()
                .filter(|&(_, host)| !prev_host.is_empty() && host == prev_host)
                .collect();
            match same_host.as_slice() {
                [(camp, host)] => Some(((*camp).to_owned(), (*host).to_owned())),
                [] => {
                    let cand_hosts: BTreeSet<&str> = cand_entries.keys().map(|&(_, h)| h).collect();
                    push_unique(
                        base_arm,
                        &prev.family,
                        "mismatched_previous_host_identity",
                        format!(
                            "cross-campaign @previous pairing for `{base_arm}:{}` refused: previous HostIdentityHard `{prev_host}` != candidate HostIdentityHard {cand_hosts:?}",
                            prev.family
                        ),
                        true,
                        blocking,
                        saw_insufficient,
                        saw_hard_failure,
                    );
                    None
                }
                many => {
                    let campaigns: Vec<&str> = many.iter().map(|&(c, _)| c).collect();
                    push_unique(
                        base_arm,
                        &prev.family,
                        "ambiguous_previous_campaign",
                        format!(
                            "cross-campaign @previous trials for `{base_arm}:{}` match multiple candidate campaigns {campaigns:?} on host `{prev_host}`",
                            prev.family
                        ),
                        false,
                        blocking,
                        saw_insufficient,
                        saw_hard_failure,
                    );
                    None
                }
            }
        } else if let Some(&(camp, host)) = same_campaign
            .iter()
            .find(|&&(_, host)| !prev_host.is_empty() && host == prev_host)
        {
            Some((camp.to_owned(), host.to_owned()))
        } else {
            let hosts: Vec<&str> = same_campaign.iter().map(|&(_, h)| h).collect();
            push_unique(
                base_arm,
                &prev.family,
                "mismatched_previous_host_identity",
                format!(
                    "same-campaign @previous trials for `{base_arm}:{}` have host `{prev_host}` != candidate HostIdentityHard {hosts:?}",
                    prev.family
                ),
                true,
                blocking,
                saw_insufficient,
                saw_hard_failure,
            );
            None
        };

        if let Some((target_campaign, target_host)) = resolved_target {
            let mut tagged = prev.clone();
            if !tagged.key.arm.ends_with("@previous") {
                tagged.key.arm = format!("{}@previous", tagged.key.arm);
            }
            tagged.key.campaign.clone_from(&target_campaign);
            matched_prev_blocks
                .entry((mk, target_campaign, target_host))
                .or_default()
                .insert(tagged.key.block);
            combined.push(tagged);
        } else {
            unmatched.push(prev);
        }
    }

    let mut expected_blocks_by_cell: BTreeMap<PreviousCellKey, usize> = BTreeMap::new();
    for (&mk, camp_hosts) in &cand_cells {
        if !is_required_product_family(input, mk.base_arm, mk.family) {
            continue;
        }
        for (&(camp, host), cand_blocks) in camp_hosts {
            expected_blocks_by_cell.insert(
                PreviousCellKey::from_match_key(mk, camp, host),
                cand_blocks.len(),
            );
        }
    }

    let mut flagged_pair_cells: BTreeSet<PreviousCellKey> = BTreeSet::new();
    for ((mk, camp, host), prev_blocks) in &matched_prev_blocks {
        if let Some(cand_blocks) = cand_cells
            .get(mk)
            .and_then(|m| m.get(&(camp.as_str(), host.as_str())))
            && cand_blocks != prev_blocks
        {
            flagged_pair_cells.insert(PreviousCellKey::from_match_key(*mk, camp, host));
            let missing_in_prev: Vec<u32> = cand_blocks.difference(prev_blocks).copied().collect();
            let extra_in_prev: Vec<u32> = prev_blocks.difference(cand_blocks).copied().collect();
            push_unique(
                mk.base_arm,
                mk.family,
                "missing_previous_pair",
                format!(
                    "@previous block pairing incomplete for `{}:{}` (missing in @previous: {missing_in_prev:?}, unmatched in @previous: {extra_in_prev:?})",
                    mk.base_arm, mk.family
                ),
                false,
                blocking,
                saw_insufficient,
                saw_hard_failure,
            );
        }
    }

    // Guarantees, cache and sandbox checks must see the same paired blocks
    // as the statistical tests. Unpaired attempts still require a provenance
    // audit but cannot supply a Standing.
    let paired_len = combined.len();
    combined.extend(unmatched.into_iter().cloned());
    let provenance =
        audit_trials_provenance(&combined, crate::types::ExecutionClass::StrictExclusive);
    combined.truncate(paired_len);

    PreparedPreviousTrials {
        combined,
        provenance,
        has_previous,
        expected_blocks_by_cell,
        flagged_pair_cells,
    }
}

struct RegressionEvalSink<'a> {
    repo_root: &'a Path,
    git: &'a dyn GitInspector,
    comparable_rivals: &'a BTreeMap<CellEligibilityKey, FeasibilityStatus>,
    blocking: &'a mut Vec<BlockingReason>,
    behind_competitors: &'a mut Vec<BehindCompetitorRow>,
    saw_insufficient: &'a mut bool,
    saw_hard_failure: &'a mut bool,
}

fn compute_manifest_standings(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
    prepared: &PreparedPreviousTrials,
    sink: &mut RegressionEvalSink<'_>,
) -> Vec<StandingComparison> {
    let mut cfg = PairedStatsConfig::confirmatory(
        input.required_products.first().cloned().unwrap_or_default(),
    )
    .with_rope_delta(input.rope_delta)
    .with_rate_card(input.rate_card.clone());
    if let Some(cal) = &input.calibration {
        cfg.alpha = cal.alpha;
    }

    let has_comparative_arms = prepared.has_previous
        || prepared.combined.iter().any(|r| {
            r.is_active()
                && !r.is_descriptive()
                && !input.required_products.iter().any(|p| p == &r.key.arm)
        });

    if let Some(manifest) = &input.claims_manifest {
        if mode == ReleaseGateMode::Release
            && let Err(error) =
                validate_release_plan(manifest, &prepared.combined, sink.repo_root, sink.git)
        {
            *sink.saw_hard_failure = true;
            sink.blocking.push(BlockingReason {
                product: "all".to_owned(),
                family_or_capability: "claims_manifest".to_owned(),
                kind: "invalid_claims_manifest".to_owned(),
                message: error.to_string(),
            });
            return Vec::new();
        }
        for violation in audit_spider_http_claims_primary(manifest) {
            *sink.saw_hard_failure = true;
            sink.blocking.push(BlockingReason {
                product: violation.arm,
                family_or_capability: violation.family,
                kind: format!("provenance_{}", violation.kind.label()),
                message: violation.message,
            });
        }
        let comparative_records = filter_comparative_records_for_manifest(
            &prepared.combined,
            &input.required_products,
            manifest,
        );
        match compare_campaign_claims(&comparative_records, manifest, &cfg) {
            Ok(standings) => standings,
            Err(err) => {
                let (kind, hard) = match &err {
                    PairingError::MissingPlannedPair { .. } => ("missing_planned_pair", false),
                    PairingError::UndeclaredEvidence { .. } => ("undeclared_evidence", true),
                    PairingError::MismatchedJoinKey { .. } => ("mismatched_join_key", true),
                    PairingError::InvalidManifest { .. } => ("invalid_claims_manifest", true),
                };
                if hard {
                    *sink.saw_hard_failure = true;
                } else {
                    *sink.saw_insufficient = true;
                }
                sink.blocking.push(BlockingReason {
                    product: "all".to_owned(),
                    family_or_capability: "claims_manifest".to_owned(),
                    kind: kind.to_owned(),
                    message: err.to_string(),
                });
                Vec::new()
            }
        }
    } else if has_comparative_arms && mode == ReleaseGateMode::Release {
        *sink.saw_insufficient = true;
        sink.blocking.push(BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "claims_manifest".to_owned(),
            kind: "missing_claims_manifest".to_owned(),
            message: "comparative trials present without a predeclared claims_manifest; release-gate never infers the plan from whichever tools returned".to_owned(),
        });
        Vec::new()
    } else {
        Vec::new()
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "previous-release standing gate keeps invalidation, reliability, publishability, regression waiver, and inconclusive owner-decision checks cohesive"
)]
fn evaluate_previous_release_standing(
    input: &ReleaseGateInput,
    st: &StandingComparison,
    mode: ReleaseGateMode,
    calibration_ok: bool,
    is_complete_cell: bool,
    evaluated_on: CalendarDate,
    sink: &mut RegressionEvalSink<'_>,
) {
    if mode != ReleaseGateMode::Release {
        return;
    }

    match st.verdict {
        StandingVerdict::Invalidated => {
            if matches!(st.invalidation, InvalidationState::InvalidatedOracle { .. }) {
                *sink.saw_hard_failure = true;
            } else {
                *sink.saw_insufficient = true;
            }
            sink.blocking.push(BlockingReason {
                product: st.candidate_arm.clone(),
                family_or_capability: st.family.clone(),
                kind: "previous_standing_invalidated".to_owned(),
                message: format!(
                    "Standing vs previous release on `{}` is invalidated: {}",
                    st.primary_metric.label(),
                    st.reason
                ),
            });
            return;
        }
        StandingVerdict::Unreliable => {
            *sink.saw_hard_failure = true;
            sink.blocking.push(BlockingReason {
                product: st.candidate_arm.clone(),
                family_or_capability: st.family.clone(),
                kind: "previous_standing_unreliable".to_owned(),
                message: format!(
                    "Standing vs previous release on `{}` is unreliable: {}",
                    st.primary_metric.label(),
                    st.reason
                ),
            });
            return;
        }
        StandingVerdict::Behind => {
            match check_regression_waiver(
                &input.regression_waivers,
                &st.candidate_arm,
                &st.family,
                evaluated_on,
            ) {
                WaiverCheck::Authorized => {}
                WaiverCheck::NotFound => {
                    *sink.saw_hard_failure = true;
                    sink.blocking.push(BlockingReason {
                        product: st.candidate_arm.clone(),
                        family_or_capability: st.family.clone(),
                        kind: "performance_regression".to_owned(),
                        message: format!(
                            "unapproved regression vs previous release on `{}` (no valid dated owner waiver): {}",
                            st.primary_metric.label(),
                            st.reason
                        ),
                    });
                }
                WaiverCheck::Rejected(why) => {
                    *sink.saw_hard_failure = true;
                    sink.blocking.push(BlockingReason {
                        product: st.candidate_arm.clone(),
                        family_or_capability: st.family.clone(),
                        kind: "performance_regression".to_owned(),
                        message: format!(
                            "regression vs previous release on `{}` (waiver rejected: {why}): {}",
                            st.primary_metric.label(),
                            st.reason
                        ),
                    });
                }
            }
            return;
        }
        StandingVerdict::Ahead | StandingVerdict::Equivalent | StandingVerdict::Inconclusive => {}
    }

    let floor = st
        .confirmatory_block_floor
        .max(calibrated_block_floor(input));
    if !st.publishable || st.blocks_total < floor {
        *sink.saw_insufficient = true;
        let kind = if st.blocks_total < floor {
            "insufficient_blocks"
        } else {
            "unpublishable_previous_standing"
        };
        sink.blocking.push(BlockingReason {
            product: st.candidate_arm.clone(),
            family_or_capability: st.family.clone(),
            kind: kind.to_owned(),
            message: format!(
                "Standing vs previous release on `{}` is not publishable (B={}/{} confirmatory floor): {}",
                st.primary_metric.label(),
                st.blocks_total,
                floor,
                st.reason
            ),
        });
        return;
    }

    if calibration_ok && is_complete_cell && inconclusive_previous_requires_owner_decision(st) {
        match check_inconclusive_promotion_decision(
            &input.inconclusive_promotion_decisions,
            &st.candidate_arm,
            &st.family,
            st.primary_metric,
            evaluated_on,
        ) {
            WaiverCheck::Authorized => {}
            WaiverCheck::NotFound => {
                *sink.saw_hard_failure = true;
                sink.blocking.push(BlockingReason {
                    product: st.candidate_arm.clone(),
                    family_or_capability: st.family.clone(),
                    kind: "inconclusive_promotion_decision_required".to_owned(),
                    message: format!(
                        "inconclusive Standing vs previous release on `{}` allows a loss strictly beyond the {:.1}% literal margin (no valid dated owner decision): {}",
                        st.primary_metric.label(),
                        st.rope_delta * 100.0,
                        st.reason
                    ),
                });
            }
            WaiverCheck::Rejected(why) => {
                *sink.saw_hard_failure = true;
                sink.blocking.push(BlockingReason {
                    product: st.candidate_arm.clone(),
                    family_or_capability: st.family.clone(),
                    kind: "inconclusive_promotion_decision_required".to_owned(),
                    message: format!(
                        "inconclusive Standing vs previous release on `{}` allows a loss strictly beyond the {:.1}% literal margin (owner decision rejected: {why}): {}",
                        st.primary_metric.label(),
                        st.rope_delta * 100.0,
                        st.reason
                    ),
                });
            }
        }
    }
}

fn record_rival_standing(
    st: &StandingComparison,
    floor: usize,
    calibration_ok: bool,
    sink: &mut RegressionEvalSink<'_>,
) {
    if st.blocks_total < floor {
        *sink.saw_insufficient = true;
        sink.blocking.push(BlockingReason {
            product: st.candidate_arm.clone(),
            family_or_capability: st.family.clone(),
            kind: "insufficient_blocks".to_owned(),
            message: format!(
                "Standing vs {} used {} blocks, below the confirmatory floor of {floor}",
                st.rival_arm, st.blocks_total
            ),
        });
        return;
    }

    if !calibration_ok
        || !st.publishable
        || st.verdict != StandingVerdict::Behind
        || st.guarantee_axis != crate::competitor::GuaranteeAxis::Matched
    {
        return;
    }
    let Some(claim_id) = &st.claim_id else {
        return;
    };
    let Some(cell) = sink
        .comparable_rivals
        .keys()
        .find(|cell| cell.matches_rival(st))
    else {
        return;
    };
    // ADR 0025 keeps the measured cause separate from the statistical verdict.
    let effect = st
        .effect_ratio_geomean
        .map_or_else(|| "behind".to_owned(), |r| format!("{r:.3}x"));
    // The release checklist renders this field, not the structured JSON.
    let gap = format!(
        "{effect} vs {} ({} / {}, {}, {}, n={}, c={}, {})",
        cell.arm,
        cell.compile_axis.label(),
        cell.guarantee_axis.label(),
        cell.lifecycle.label(),
        cell.network_profile.proving_ground_arg(),
        cell.workload_size
            .map_or_else(|| "unspecified".to_owned(), |n| n.to_string()),
        cell.concurrency,
        cell.allocator.as_deref().unwrap_or("unspecified"),
    );
    sink.behind_competitors.push(BehindCompetitorRow {
        claim_id: claim_id.clone(),
        cell: cell.clone(),
        candidate_allocator: st.candidate_allocator.clone(),
        candidate_build: st.candidate_build.clone(),
        rival_build: st.rival_build.clone(),
        product: st.candidate_arm.clone(),
        family: st.family.clone(),
        competitor: st.rival_arm.clone(),
        metric: st.primary_metric.label().to_owned(),
        gap,
        measured_cause: String::new(),
        statistical_reason: Some(st.reason.clone()),
        next_cut: "pending owner review".to_owned(),
    });
}

fn evaluate_standings_and_regressions(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
    confirmatory: bool,
    evaluated_on: CalendarDate,
    prepared: &PreparedPreviousTrials,
    sink: &mut RegressionEvalSink<'_>,
) -> Vec<StandingComparison> {
    if mode == ReleaseGateMode::Release
        && prepared.has_previous
        && let Err(message) =
            validate_previous_builds(&prepared.combined, input.claims_manifest.as_ref())
    {
        *sink.saw_hard_failure = true;
        sink.blocking.push(BlockingReason {
            product: "all".to_owned(),
            family_or_capability: "previous_release_trials".to_owned(),
            kind: "invalid_previous_build".to_owned(),
            message,
        });
        return Vec::new();
    }
    let all_standings = compute_manifest_standings(input, mode, prepared, sink);
    // Keep the views and manifest diagnostics. Invalid provenance cannot
    // establish a ratio or justify requesting a regression waiver.
    if mode == ReleaseGateMode::Release && !prepared.provenance.claim_eligible {
        return Vec::new();
    }
    let is_excluded_rival = |st: &StandingComparison| {
        prepared
            .provenance
            .excluded_tools
            .iter()
            .any(|excl| excl.arm == st.rival_arm && excl.family == st.family)
    };

    let mut paired_previous_blocks: BTreeMap<PreviousCellKey, usize> = BTreeMap::new();
    let mut active_standings = Vec::with_capacity(all_standings.len());
    let calibrated_floor = calibrated_block_floor(input);
    for mut st in all_standings {
        let floor = st.confirmatory_block_floor.max(calibrated_floor);
        if mode == ReleaseGateMode::Release && st.blocks_total < floor {
            st.publishable = false;
            if matches!(
                st.verdict,
                StandingVerdict::Behind | StandingVerdict::Ahead | StandingVerdict::Equivalent
            ) {
                st.verdict = StandingVerdict::Inconclusive;
                st.reason = format!(
                    "{} paired blocks, below the required floor of {floor}",
                    st.blocks_total
                );
            }
        }
        if let Some(prev_base) = st.rival_arm.strip_suffix("@previous") {
            if prev_base != st.candidate_arm {
                continue;
            }
            let cell_key = PreviousCellKey::from_standing(&st);
            let is_complete_cell = !prepared.flagged_pair_cells.contains(&cell_key)
                && prepared
                    .expected_blocks_by_cell
                    .get(&cell_key)
                    .is_none_or(|&expected| st.blocks_total >= expected);
            let entry = paired_previous_blocks.entry(cell_key).or_insert(0);
            *entry = (*entry).max(st.blocks_total);

            evaluate_previous_release_standing(
                input,
                &st,
                mode,
                confirmatory,
                is_complete_cell,
                evaluated_on,
                sink,
            );
        } else if is_excluded_rival(&st) {
            // Excluded recovery-lacking rivals are already in `rival_failures`.
            continue;
        } else if mode == ReleaseGateMode::Release {
            record_rival_standing(&st, floor, confirmatory, sink);
        }
        // Retain diagnostic comparisons and previous-release regression checks
        // without certifying a contaminated or uncalibrated campaign.
        if mode == ReleaseGateMode::Release && !confirmatory {
            st.publishable = false;
        }
        active_standings.push(st);
    }

    if prepared.has_previous && mode == ReleaseGateMode::Release {
        check_required_previous_coverage(
            input,
            &prepared.expected_blocks_by_cell,
            &prepared.flagged_pair_cells,
            &paired_previous_blocks,
            sink.blocking,
            sink.saw_insufficient,
        );
    }

    active_standings
}

fn check_required_previous_coverage(
    input: &ReleaseGateInput,
    expected_blocks_by_cell: &BTreeMap<PreviousCellKey, usize>,
    flagged_pair_cells: &BTreeSet<PreviousCellKey>,
    paired_previous_blocks: &BTreeMap<PreviousCellKey, usize>,
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
) {
    fn has_host_or_campaign_error(
        blocking: &[BlockingReason],
        product: &str,
        family: &str,
    ) -> bool {
        blocking.iter().any(|b| {
            b.product == product
                && b.family_or_capability == family
                && matches!(
                    b.kind.as_str(),
                    "mismatched_previous_host_identity" | "ambiguous_previous_campaign"
                )
        })
    }

    let mut covered_product_families: BTreeSet<(&str, &str)> = BTreeSet::new();
    for (cell_key, &expected) in expected_blocks_by_cell {
        covered_product_families.insert((cell_key.base_arm.as_str(), cell_key.family.as_str()));
        if flagged_pair_cells.contains(cell_key)
            || has_host_or_campaign_error(blocking, &cell_key.base_arm, &cell_key.family)
        {
            continue;
        }
        let paired = paired_previous_blocks.get(cell_key).copied().unwrap_or(0);
        if paired < expected {
            *saw_insufficient = true;
            blocking.push(BlockingReason {
                product: cell_key.base_arm.clone(),
                family_or_capability: cell_key.family.clone(),
                kind: "missing_previous_pair".to_owned(),
                message: format!(
                    "required product/family `{}:{}` cell (campaign={}, compile={}, guarantee={}, lifecycle={}, concurrency={}) has {paired} paired @previous block(s) (expected {expected})",
                    cell_key.base_arm,
                    cell_key.family,
                    cell_key.campaign,
                    cell_key.compile_axis.label(),
                    cell_key.guarantee_axis.label(),
                    cell_key.lifecycle.label(),
                    cell_key.concurrency,
                ),
            });
        }
    }

    for req_product in &input.required_products {
        if let Some(req_families) = input.required_families.get(req_product) {
            for fam in req_families {
                if covered_product_families.contains(&(req_product.as_str(), fam.as_str()))
                    || has_host_or_campaign_error(blocking, req_product, fam)
                {
                    continue;
                }
                let already_flagged = blocking.iter().any(|b| {
                    b.product == *req_product
                        && b.family_or_capability == *fam
                        && b.kind == "missing_previous_pair"
                });
                if already_flagged {
                    continue;
                }
                *saw_insufficient = true;
                blocking.push(BlockingReason {
                    product: req_product.clone(),
                    family_or_capability: fam.clone(),
                    kind: "missing_previous_pair".to_owned(),
                    message: format!(
                        "required product/family `{req_product}:{fam}` has 0 paired @previous block(s) (expected at least 1)"
                    ),
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CalendarDate {
    year: i32,
    month: u8,
    day: u8,
}

impl std::fmt::Display for CalendarDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl CalendarDate {
    fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let parts: Vec<&str> = trimmed.split('-').collect();
        if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
            return Err(format!("invalid YYYY-MM-DD date `{raw}`"));
        }
        let year: i32 = parts[0]
            .parse()
            .map_err(|_| format!("invalid year in `{raw}`"))?;
        let month: u8 = parts[1]
            .parse()
            .map_err(|_| format!("invalid month in `{raw}`"))?;
        let day: u8 = parts[2]
            .parse()
            .map_err(|_| format!("invalid day in `{raw}`"))?;
        if !(1..=12).contains(&month) {
            return Err(format!("month out of range in `{raw}`"));
        }
        let max_day = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                    29
                } else {
                    28
                }
            }
            _ => 0,
        };
        if day == 0 || day > max_day {
            return Err(format!("day out of range in `{raw}`"));
        }
        Ok(Self { year, month, day })
    }

    fn today_utc() -> Self {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let z = i64::try_from(secs / 86_400).unwrap_or(0) + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = i32::try_from(y + i64::from(m <= 2)).unwrap_or(1970);
        let month = u8::try_from(m).unwrap_or(1);
        let day = u8::try_from(d).unwrap_or(1);
        Self { year, month, day }
    }
}

fn resolve_evaluation_date(
    raw: Option<&str>,
    blocking: &mut Vec<BlockingReason>,
    saw_hard_failure: &mut bool,
) -> CalendarDate {
    match raw {
        Some(value) => match CalendarDate::parse(value) {
            Ok(date) => date,
            Err(err) => {
                *saw_hard_failure = true;
                blocking.push(BlockingReason {
                    product: "all".to_owned(),
                    family_or_capability: "waivers".to_owned(),
                    kind: "invalid_evaluation_date".to_owned(),
                    message: format!("invalid evaluated_on date: {err}"),
                });
                CalendarDate::today_utc()
            }
        },
        None => CalendarDate::today_utc(),
    }
}

enum WaiverCheck {
    Authorized,
    NotFound,
    Rejected(String),
}

fn validate_dated_owner_approval(
    label: &str,
    approved_by: &str,
    approved_on_raw: &str,
    expires_on_raw: &str,
    reason: &str,
    evaluated_on: CalendarDate,
) -> Result<(), String> {
    if approved_by.trim().is_empty() {
        return Err(format!("{label} `approved_by` must not be empty"));
    }
    if reason.trim().is_empty() {
        return Err(format!("{label} `reason` must not be empty"));
    }
    let approved_on = CalendarDate::parse(approved_on_raw)
        .map_err(|err| format!("invalid {label} `approved_on`: {err}"))?;
    let expires_on = CalendarDate::parse(expires_on_raw)
        .map_err(|err| format!("invalid {label} `expires_on`: {err}"))?;
    if expires_on < approved_on {
        return Err(format!(
            "{label} `expires_on` ({expires_on_raw}) precedes `approved_on` ({approved_on_raw})"
        ));
    }
    if evaluated_on < approved_on {
        return Err(format!(
            "{label} is not yet active: `approved_on` ({approved_on_raw}) is after evaluation date ({evaluated_on})"
        ));
    }
    if evaluated_on > expires_on {
        return Err(format!(
            "{label} expired on {expires_on_raw} (approved by `{approved_by}` on {approved_on_raw})"
        ));
    }
    Ok(())
}

fn check_regression_waiver(
    waivers: &[RegressionWaiver],
    product: &str,
    family: &str,
    evaluated_on: CalendarDate,
) -> WaiverCheck {
    let mut last_rejection: Option<String> = None;
    for waiver in waivers
        .iter()
        .filter(|w| w.product == product && w.family == family)
    {
        match validate_dated_owner_approval(
            "waiver",
            &waiver.approved_by,
            &waiver.approved_on,
            &waiver.expires_on,
            &waiver.reason,
            evaluated_on,
        ) {
            Ok(()) => return WaiverCheck::Authorized,
            Err(why) => last_rejection = Some(why),
        }
    }
    match last_rejection {
        Some(why) => WaiverCheck::Rejected(why),
        None => WaiverCheck::NotFound,
    }
}

fn check_inconclusive_promotion_decision(
    decisions: &[InconclusivePromotionDecision],
    product: &str,
    family: &str,
    metric: PrimaryMetric,
    evaluated_on: CalendarDate,
) -> WaiverCheck {
    let mut last_rejection: Option<String> = None;
    for decision in decisions.iter().filter(|d| {
        d.product == product && d.family == family && d.primary_metric.is_none_or(|m| m == metric)
    }) {
        match validate_dated_owner_approval(
            "owner decision",
            &decision.approved_by,
            &decision.approved_on,
            &decision.expires_on,
            &decision.reason,
            evaluated_on,
        ) {
            Ok(()) => return WaiverCheck::Authorized,
            Err(why) => last_rejection = Some(why),
        }
    }
    match last_rejection {
        Some(why) => WaiverCheck::Rejected(why),
        None => WaiverCheck::NotFound,
    }
}

fn load_ndjson_file(path: &Path) -> Result<Vec<Layer3TrialRecord>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed reading NDJSON trials `{}`: {err}", path.display()))?;
    parse_ndjson(&raw).map_err(|err| format!("failed parsing `{}`: {err}", path.display()))
}

fn filter_comparative_records_for_manifest(
    combined: &[Layer3TrialRecord],
    required_products: &[String],
    manifest: &ClaimsManifest,
) -> Vec<Layer3TrialRecord> {
    type CellId<'a> = (
        &'a str,
        &'a str,
        crate::competitor::LifecycleKind,
        &'a str,
        Option<u64>,
        crate::competitor::CompileAxis,
        crate::competitor::GuaranteeAxis,
        Option<&'a str>,
        u32,
    );
    fn cell_of(r: &Layer3TrialRecord) -> CellId<'_> {
        (
            r.family.as_str(),
            r.key.host_id.as_str(),
            r.lifecycle,
            r.key.workload_digest.as_str(),
            r.key.workload_size,
            r.key.compile_axis,
            r.key.guarantee_axis,
            r.key.settings_profile.as_deref(),
            r.key.concurrency,
        )
    }
    let mut arms_by_cell: BTreeMap<CellId<'_>, BTreeSet<&str>> = BTreeMap::new();
    for rec in combined
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive())
    {
        arms_by_cell
            .entry(cell_of(rec))
            .or_default()
            .insert(rec.key.arm.as_str());
    }
    combined
        .iter()
        .filter(|rec| {
            if !rec.is_active() || rec.is_descriptive() {
                return false;
            }
            let cell_arms = arms_by_cell.get(&cell_of(rec));
            let is_standalone_required_product = cell_arms.is_some_and(|arms| arms.len() == 1)
                && required_products.iter().any(|p| p == &rec.key.arm);
            let targeted_by_manifest = manifest.claims.iter().any(|c| {
                c.family == rec.family
                    && c.compile_axis == rec.key.compile_axis
                    && c.guarantee_axis == rec.key.guarantee_axis
                    && c.concurrency == rec.key.concurrency
                    && (c.candidate_arm == rec.key.arm || c.rival_arm == rec.key.arm)
            });
            !is_standalone_required_product || targeted_by_manifest
        })
        .cloned()
        .collect()
}

fn load_claims_manifest_file(path: &Path) -> Result<ClaimsManifest, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed reading claims manifest `{}`: {err}", path.display()))?;
    serde_json::from_str(&raw).map_err(|err| format!("failed parsing `{}`: {err}", path.display()))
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
        rival_failures: Vec::new(),
        invalidated_cells: Vec::new(),
        views: Vec::new(),
        standings: Vec::new(),
        baseline_established: None,
        action_outcomes: Vec::new(),
    }
}

fn load_calibrated_relative(
    base_dir: &Path,
    rel: &Path,
    copy: Option<&CalibrationConfig>,
    mode: ReleaseGateMode,
) -> Result<CalibrationConfig, Box<ReleaseGateDecision>> {
    load_matching_calibration(&base_dir.join(rel), copy).map_err(|err| {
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
            family_or_capability: if kind == "invalid_calibration_config" {
                "calibration"
            } else {
                "input"
            }
            .to_owned(),
            kind: kind.to_owned(),
            message,
        }],
        behind_competitors: Vec::new(),
        rival_failures: Vec::new(),
        invalidated_cells: Vec::new(),
        views: Vec::new(),
        standings: Vec::new(),
        baseline_established: None,
        action_outcomes: Vec::new(),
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
    previous_release_trials: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    previous_release_trials_path: Option<PathBuf>,
    #[serde(default)]
    behind_competitors: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    host: Option<SummaryHost>,
    #[serde(default)]
    calibration: Option<CalibrationConfig>,
    #[serde(default)]
    calibration_path: Option<PathBuf>,
    #[serde(default)]
    regression_waivers: Vec<RegressionWaiver>,
    #[serde(default)]
    evaluated_on: Option<String>,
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
                decision: ReleaseGateDecisionKind::Block,
                ..fail_closed_failed(
                    mode,
                    "invalid_gate_input",
                    format!("failed parsing `{}`: {err}", input_file.display()),
                )
            };
        }
    };

    if mode == ReleaseGateMode::Release
        && (!parsed.previous_release_trials.is_empty()
            || parsed.previous_release_trials_path.is_some())
    {
        return fail_closed_insufficient(
            mode,
            "missing_candidate_trials",
            "raw previous release evidence requires raw candidate trials".to_owned(),
        );
    }

    if !parsed.behind_competitors.is_empty()
        || raw.get("claims_manifest").is_some_and(|m| !m.is_null())
        || raw
            .get("claims_manifest_path")
            .is_some_and(|p| !p.is_null())
    {
        return fail_closed_insufficient(
            mode,
            "unverified_competitor_claims",
            "comparative claims require the predeclared plan and raw candidate trials".to_owned(),
        );
    }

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

    evaluate_first_party_summary(&parsed, input_file, mode)
}

fn evaluate_first_party_summary(
    parsed: &SummaryGateInput,
    input_file: &Path,
    mode: ReleaseGateMode,
) -> ReleaseGateDecision {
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

    let evaluated_on = resolve_evaluation_date(
        parsed.evaluated_on.as_deref(),
        &mut blocking,
        &mut saw_hard_failure,
    );

    if mode == ReleaseGateMode::Release {
        check_summary_calibration(
            parsed,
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
                parsed,
                &first_party_rows,
                evaluated_on,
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
        behind_competitors: Vec::new(),
        rival_failures: Vec::new(),
        invalidated_cells: Vec::new(),
        views: Vec::new(),
        standings: Vec::new(),
        baseline_established: None,
        action_outcomes: Vec::new(),
    }
}

fn check_summary_calibration(
    parsed: &SummaryGateInput,
    input_file: &Path,
    blocking: &mut Vec<BlockingReason>,
    saw_insufficient: &mut bool,
    saw_hard_failure: &mut bool,
) {
    let result = if let Some(rel) = &parsed.calibration_path {
        let base_dir = input_file.parent().unwrap_or_else(|| Path::new("."));
        load_matching_calibration(&base_dir.join(rel), parsed.calibration.as_ref()).map(|_| ())
    } else if let Some(config) = &parsed.calibration {
        config.require_calibrated()
    } else {
        load_builtin_calibrated().map(|_| ())
    };
    record_calibration_error(result, blocking, saw_insufficient, saw_hard_failure);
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
    evaluated_on: CalendarDate,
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
            record_summary_claim_regression(
                claim,
                c,
                p,
                higher_is_better,
                &parsed.regression_waivers,
                evaluated_on,
                blocking,
                saw_hard_failure,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "cohesive per-claim regression and waiver check helper"
)]
fn record_summary_claim_regression(
    claim: &SummaryClaim,
    cand_val: f64,
    prev_val: f64,
    higher_is_better: bool,
    waivers: &[RegressionWaiver],
    evaluated_on: CalendarDate,
    blocking: &mut Vec<BlockingReason>,
    saw_hard_failure: &mut bool,
) {
    let effective_delta = if claim.delta_approved_by_owner {
        claim.delta
    } else {
        0.0
    };
    let regressed = if higher_is_better {
        (prev_val - cand_val) / prev_val > effective_delta
    } else {
        (cand_val - prev_val) / prev_val > effective_delta
    };
    let unapproved_delta_claim = !claim.delta_approved_by_owner && claim.delta > 0.0;
    if !(regressed || unapproved_delta_claim) {
        return;
    }
    match check_regression_waiver(waivers, &claim.product, &claim.family, evaluated_on) {
        WaiverCheck::Authorized => {}
        WaiverCheck::NotFound => {
            *saw_hard_failure = true;
            let (kind, message) = if regressed {
                (
                    "performance_regression",
                    format!(
                        "{} regressed from {prev_val} to {cand_val} beyond allowed delta {:.1}% (owner_approved={}, no valid dated waiver)",
                        claim.primary_metric,
                        effective_delta * 100.0,
                        claim.delta_approved_by_owner
                    ),
                )
            } else {
                (
                    "unapproved_claim_delta",
                    format!(
                        "claim for `{}` / `{}` declares delta {:.1}% without owner approval or a dated waiver",
                        claim.product,
                        claim.family,
                        claim.delta * 100.0
                    ),
                )
            };
            blocking.push(BlockingReason {
                product: claim.product.clone(),
                family_or_capability: claim.family.clone(),
                kind: kind.to_owned(),
                message,
            });
        }
        WaiverCheck::Rejected(why) => {
            *saw_hard_failure = true;
            blocking.push(BlockingReason {
                product: claim.product.clone(),
                family_or_capability: claim.family.clone(),
                kind: "performance_regression".to_owned(),
                message: format!(
                    "{} failed regression/approval check from {prev_val} to {cand_val} (waiver rejected: {why})",
                    claim.primary_metric
                ),
            });
        }
    }
}
