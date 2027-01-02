//! Full Layers 1–3 Baseline 0 campaign orchestrator (`just bench baseline-0`)
//! and `#4180` archival / E-Divisive checkpoint / verbatim reproduction /
//! Innovation Brief tooling (Spec #4145, tickets #4179 & #4180).
//!
//! Size: one concern — end-to-end Baseline 0 campaign orchestration, self-checks,
//! private archival bundle writer, E-Divisive checkpoint emitter, and Innovation Brief renderer.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ablation::{
    AblationProduct, AblationReport, AblationRequest, run_ablation_with_backend_locked,
};
use crate::backend::HostBackend;
use crate::bricks::all_bricks;
use crate::calibrate::{
    AA_CALIBRATION_REPLICATES, CalibrationPlanError, IntraBinaryAaResult,
    MIN_CONFIRMATORY_CALIBRATION_BLOCKS, verify_aa_parameters, verify_aa_zero_of_299,
};
use crate::calibration::{
    CalibrationConfig, DEFAULT_PLANNED_HYPOTHESES, RopeMarginClass, confirmatory_block_floor,
    load_builtin_calibration, load_calibration_from_path, save_calibration_to_path,
};
use crate::compare::{
    CampaignTier, CompareRequest, DEFAULT_COMPARE_SEED, ShippedBinariesMetadata,
    run_competitive_campaign_with_backend_locked, selected_axis_pairs,
    verify_requested_shipped_binaries,
};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind, default_workspace_root};
use crate::extraction::{
    DEFAULT_CORPUS_SEED, DEFAULT_PAGES_PER_TEMPLATE, ExtractionReport, ExtractionRequest,
    run_extraction_with_backend_locked,
};
use crate::identity::HostIdentity;
use crate::open_loop::{
    ArrivalSchedule, OpenLoopReport, OpenLoopRequest, OpenLoopTarget,
    run_open_loop_with_backend_locked,
};
use crate::release_gate::{
    ReleaseGateDecision, ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    evaluate_release_gate_in_workspace,
};
use crate::runner::{MicroRunRequest, WorkerRebuildPolicy, run_micro_with_backend_locked};
use crate::schema::{MeasurementMode, MicroError, TrialArtifact};
use crate::session::{
    HostSessionParams, acquire_host_lock, format_utc_now, native_backend, open_host_session,
    resolve_git_head_sha, write_pretty_json,
};
use crate::stats::{ClaimsManifest, check_inference_resolution};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey, parse_ndjson,
    serialize_ndjson,
};
use crate::types::{
    ComparisonVersionTrack, CpuUsage, ExecutableCacheEvidence, ExecutionClass, JobInputs,
    MemorySample, Metric, MissingReason, NetworkLatencyProfile, NetworkShaperMode, PageCacheMode,
    ProcessTreeUsage, SHIPPED_LINUX_MUSL_TARGET, TrialProvenance, TrialWorkload,
};
use crate::valgrind::ValgrindPolicy;
use crate::views::{CellThreePlusOneViews, ComputeRateCard, build_views};

/// Schema version stamped on every Baseline 0 JSON report.
pub const BASELINE_0_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.baseline-0.v1";

/// Schema version matching `xtask/src/perf/checkpoint_series.rs` (`SCHEMA_VERSION = 1`).
pub const EDIVISIVE_CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// Default Layer 3 scenarios scheduled by Baseline 0, aligned with
/// [`crate::compare::DEFAULT_COMPARE_SCENARIOS`] and [`baseline_0_required_families`]
/// (including Collie's required `"browser"` scenario).
pub const BASELINE_0_LAYER3_SCENARIOS: [&str; 4] = crate::compare::DEFAULT_COMPARE_SCENARIOS;

// Requested limits precede scenario-specific limits, such as a single browser navigation.
const LAYER3_REQUESTED_PAGES: u64 = 10;
const LAYER3_REQUESTED_CONCURRENCY: u32 = 4;
const LAYER3_TIMEOUT_MS: u64 = 60_000;

/// Default Layer 1 smoke reproduction command embedded in Baseline 0 reports,
/// targeting a registered non-opt-in brick (`parse-extract/dom-query-tree`).
pub const BASELINE_0_SMOKE_REPRODUCTION_COMMAND: &str =
    "just bench micro parse-extract/dom-query-tree --mode counted --skip-valgrind";

/// Derives the distinct Layer 1 microbenchmark family names in deterministic
/// registration order from [`all_bricks`], retaining every family that has at
/// least one non-`opt_in_scale` brick so whole-family dispatch always resolves.
#[must_use]
pub fn baseline_0_layer1_families() -> Vec<String> {
    let mut families = Vec::new();
    for brick in all_bricks() {
        if !brick.opt_in_scale && !families.iter().any(|f: &String| f == brick.family) {
            families.push(brick.family.to_owned());
        }
    }
    families
}

/// Required `(product -> families)` map enforced by Baseline 0's `release-gate`.
#[must_use]
pub fn baseline_0_required_families() -> BTreeMap<String, Vec<String>> {
    let mut required_families = BTreeMap::new();
    required_families.insert("foxhound".to_owned(), vec!["raw".to_owned()]);
    required_families.insert("collie".to_owned(), vec!["browser".to_owned()]);
    required_families
}

/// Exact Layer 2 Foxhound ablation toggle count (`12` features, Spec #4143 / #4145).
pub const BASELINE_0_FOXHOUND_ABLATION_FEATURES: usize = 12;

/// Exact Layer 2 Collie ablation control count (`6` controls on `/plain` and `/ads`).
pub const BASELINE_0_COLLIE_ABLATION_CONTROLS: usize = 6;

/// Exact Layer 2 extraction corpus template count (`5` templates).
pub const BASELINE_0_EXTRACTION_TEMPLATES: usize = 5;

/// Deterministic execution plan for a full Layers 1–3 Baseline 0 campaign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline0CampaignPlan {
    /// Layer 1 brick families derived from [`all_bricks`] and executed under `--mode both`.
    pub layer1_families: Vec<String>,
    /// Scheduled Layer 1 brick count executed across [`Self::layer1_families`] (excluding `opt_in_scale` bricks).
    pub layer1_brick_count: usize,
    /// Count of `opt_in_scale` Layer 1 bricks excluded from whole-family sweeps.
    pub layer1_opt_in_scale_brick_count: usize,
    /// Layer 1 measurement mode (`both`).
    pub layer1_mode: MeasurementMode,
    /// Layer 2 Foxhound ablation feature count (`12`).
    pub layer2_foxhound_features: usize,
    /// Layer 2 Collie ablation control count (`6`) on `/plain` and `/ads`.
    pub layer2_collie_controls: usize,
    /// Layer 2 Collie pages (`/plain`, `/ads`).
    pub layer2_collie_pages: Vec<String>,
    /// Layer 2 extraction Pareto frontier template count (`5`).
    pub layer2_extraction_templates: usize,
    /// Layer 2 open-loop `HdrHistogram` targets (all 5 targets).
    pub layer2_open_loop_targets: Vec<String>,
    /// Layer 3 competitor tier (`core`).
    pub layer3_tier: CampaignTier,
    /// Requested adapter lifecycle, including any unmatched descriptive cells.
    pub layer3_lifecycle: LifecycleKind,
    /// Layer 3 scenarios scheduled for every network profile (aligned with required families).
    pub layer3_scenarios: Vec<String>,
    /// Layer 3 orthogonal 2-axis cells (`Base x Matched`, `Peak x Default`, `Peak x Matched`).
    pub layer3_axes: Vec<(CompileAxis, GuaranteeAxis)>,
    /// Layer 3 shaped RTT profiles (`0 / 20 / 100 / 300 ms`).
    pub layer3_network_profiles: Vec<NetworkLatencyProfile>,
    /// Layer 3 paired blocks. The built-in dry run exercises the confirmatory floor.
    pub layer3_blocks: u32,
    /// Active network shaper mode (`tc-netem` or `proving-ground-userspace`).
    pub network_shaper: NetworkShaperMode,
}

/// Summary of captured Layer 1 and Layer 2 artifacts retained from a Baseline 0 run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedLayerArtifacts {
    /// Number of Layer 1 `TrialArtifact`s captured.
    pub layer1_micro_artifacts: usize,
    /// Number of Layer 2 `AblationReport`s captured (`foxhound` + `collie`).
    pub layer2_ablation_reports: usize,
    /// Whether the Layer 2 extraction Pareto report was captured.
    pub layer2_extraction_captured: bool,
    /// Whether the Layer 2 open-loop `HdrHistogram` report was captured.
    pub layer2_open_loop_captured: bool,
}

/// Raw captured Layer 1–3 outputs before archival persistence.
struct LiveLayerOutputs {
    layer1_micro: Vec<TrialArtifact>,
    layer2_ablation: Vec<AblationReport>,
    layer2_extraction: Option<ExtractionReport>,
    layer2_open_loop: Option<OpenLoopReport>,
    layer3_trials: Vec<Layer3TrialRecord>,
    layer3_claims_manifest: Option<ClaimsManifest>,
}

impl LiveLayerOutputs {
    fn summary(&self) -> CapturedLayerArtifacts {
        CapturedLayerArtifacts {
            layer1_micro_artifacts: self.layer1_micro.len(),
            layer2_ablation_reports: self.layer2_ablation.len(),
            layer2_extraction_captured: self.layer2_extraction.is_some(),
            layer2_open_loop_captured: self.layer2_open_loop.is_some(),
        }
    }
}

/// Automated Baseline 0 artifact self-check verdict (`#4179` AC2 & AC3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "serialized self-check report exposes independent boolean audit predicates"
)]
pub struct Baseline0SelfCheck {
    /// `true` iff every automated Baseline 0 invariant passed.
    pub passed: bool,
    /// Zero `invalidated_host` blocks in retained `strict-exclusive` data.
    pub zero_invalidated_host_blocks: bool,
    /// `100%` `same_work_ok` across all active comparative Layer 3 trials.
    pub all_same_work_ok: bool,
    /// `100%` `oracle_ok` across all active comparative Layer 3 trials.
    pub all_oracle_ok: bool,
    /// `just bench release-gate` passed (`decision == Pass`).
    pub release_gate_passed: bool,
    /// `release-gate` emitted non-empty `baseline_established` output.
    pub baseline_established_non_empty: bool,
    /// Human-readable failure messages.
    pub failures: Vec<String>,
}

/// Host fingerprint matching `xtask/src/perf/reference_cache.rs::HostFingerprint`
/// (`#[serde(deny_unknown_fields)]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EDivisiveHostFingerprint {
    /// Host CPU model string.
    pub cpu_model: String,
    /// Kernel release string (`uname -sr` on Unix, matching `xtask perf`).
    pub kernel: String,
    /// Rust compiler version string (`rustc --version`).
    pub rustc_version: String,
    /// CI image digest (`goodfetch-ci:<16-hex>` of `ci/image/Containerfile`, or `"none"`).
    pub ci_image_digest: String,
}

/// Closed checkpoint kind matching `xtask/src/perf/checkpoint_series.rs::CheckpointKind`.
///
/// Only publishable Baseline 0 runs may emit `milestone` checkpoints; dry-run
/// and non-publishable executions fail closed instead of polluting the series.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EDivisiveCheckpointKind {
    /// Publishable Baseline 0 milestone checkpoint (`"milestone"`).
    Milestone,
}

/// One append-only checkpoint JSONL line compatible with
/// `xtask/src/perf/checkpoint_series.rs::Checkpoint` (`#[serde(deny_unknown_fields)]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EDivisiveCheckpoint {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Git commit SHA on `main`.
    pub commit: String,
    /// RFC 3339 UTC timestamp.
    pub recorded_at: String,
    /// Closed checkpoint kind (`"milestone"` for publishable Baseline 0 runs).
    pub kind: EDivisiveCheckpointKind,
    /// Strictly host-local fingerprint.
    pub fingerprint: EDivisiveHostFingerprint,
    /// Named Baseline 0 summary metrics keyed by full experimental coordinates.
    pub metrics: BTreeMap<String, f64>,
}

/// Per-metric optimization bottleneck row for the Baseline 0 Innovation Brief (`#4180`, `#4458`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InnovationBottleneckRow {
    /// Deterministic rank (`1` = highest normalized compute-density cost `$/1,000 verified`,
    /// tie-broken by `CPU·s`, `RAM·GB·s`, product, and family without unit-mixing scores).
    pub rank: usize,
    /// Goodfetch Product (`foxhound` or `collie`).
    pub product: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Exact cell coordinates shared with checkpoint metrics.
    pub cell: String,
    /// Mean per-block process-tree CPU seconds including separate client usage.
    pub cpu_seconds: f64,
    /// Mean per-block memory-time integral (`RAM·GB·s`) including separate client usage.
    pub ram_gb_seconds: f64,
    /// Normalized compute-density cost (`$/1,000 verified results`).
    pub compute_density_usd_per_1k: f64,
    /// Ratio of aggregate CPU time to wall time (`cpu_total / wall`, unclamped on multi-core workloads).
    pub on_cpu_share: f64,
    /// Off-CPU waiting share (explicitly tagged `Missing(NotInstrumented)` unless kernel scheduler probes exist).
    pub off_cpu_share: Metric<f64>,
}

/// Rendered internal Baseline 0 Innovation Brief (`#4180`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InnovationBrief {
    /// Ranked Foxhound and Collie bottlenecks.
    pub ranked_bottlenecks: Vec<InnovationBottleneckRow>,
    /// Rendered Markdown brief.
    pub markdown: String,
}

/// Metadata written to the private archival bundle (`goodfetch/local-controlled-reports`, `#4180`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateArchiveBundle {
    /// Root directory of the private archive bundle.
    pub archive_dir: PathBuf,
    /// Path to raw Layer 3 NDJSON trials (`trials.ndjson`).
    pub trials_ndjson: PathBuf,
    /// Path to the combined pre-run plans (`trials.claims.json`).
    pub claims_json: PathBuf,
    /// Path to persisted calibrated config (`calibration.toml`).
    pub calibration_toml: PathBuf,
    /// Path to structured `HostIdentity` JSON (`host-identity.json`).
    pub host_identity_json: PathBuf,
    /// Path to rendered Markdown `HostIdentity` card (`host-identity.md`).
    pub host_identity_md: PathBuf,
    /// Path to rendered Baseline 0 Markdown report (`report.md`).
    pub report_md: PathBuf,
    /// Path to rendered Innovation Brief (`innovation-brief.md`).
    pub innovation_brief_md: PathBuf,
    /// Path to archive manifest (`archive-manifest.json`).
    pub manifest_json: PathBuf,
    /// Always `false`: competitive claims are never published publicly on `main` before RC + 14-day window.
    pub public_claims_on_main: bool,
}

/// Request parameters for [`run_baseline_0`] / [`run_baseline_0_with_backend`].
#[derive(Clone, Debug)]
pub struct Baseline0Request {
    /// Candidate version label stamped onto `release-gate` and archival metadata.
    pub candidate_version: String,
    /// Git commit SHA (resolved from `HEAD` when `None`).
    pub commit: Option<String>,
    /// Optional explicit `calibration.toml` path (defaults to built-in `calibration.toml`).
    pub calibration_config: Option<PathBuf>,
    /// Run full orchestration plan, host lock/netem checks, self-checks, release-gate,
    /// archival writer, E-Divisive checkpoint, and Innovation Brief with hermetic fixture
    /// trials (zero timed benchmark execution).
    pub dry_run: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    pub allow_dev_slot: bool,
    /// Allow user-space Proving ground shaper instead of requiring Linux kernel `tc netem`.
    pub allow_userspace_shaper: bool,
    /// Optional lock file path override (for parallel tests).
    pub lock_path: Option<PathBuf>,
    /// Optional private archive bundle output directory (`goodfetch/local-controlled-reports`).
    pub archive_dir: Option<PathBuf>,
    /// Optional append-only local E-Divisive checkpoint JSONL path (`perf-checkpoints.jsonl`).
    pub checkpoint_out: Option<PathBuf>,
    /// Optional Innovation Brief Markdown output path.
    pub brief_out: Option<PathBuf>,
    /// Optional full Baseline 0 JSON report output path.
    pub json_out: Option<PathBuf>,
    /// Optional shipped Foxhound `Base` executable verified via `--version` and `--build-info-json`.
    pub foxhound_base_bin: Option<PathBuf>,
    /// Optional shipped Foxhound `Peak` executable verified via `--version` and `--build-info-json`.
    pub foxhound_peak_bin: Option<PathBuf>,
    /// Optional shipped Collie `Base` executable verified via `--version` and `--build-info-json`.
    pub collie_base_bin: Option<PathBuf>,
    /// Optional shipped Collie `Peak` executable verified via `--version` and `--build-info-json`.
    pub collie_peak_bin: Option<PathBuf>,
    /// Optional competitor registry directory override for Layer 3 dispatch.
    pub registry_dir: Option<PathBuf>,
    /// Optional workspace root override for git HEAD and Layer 3 dispatch.
    pub workspace_root: Option<PathBuf>,
    /// Optional explicit `goodfetch-proving-ground` binary override for Layer 3 dispatch.
    pub proving_ground_bin: Option<PathBuf>,
    /// Layer 3 adapter lifecycle (`cold` or `warm`, `#4790`).
    pub lifecycle: LifecycleKind,
    /// Optional `#4178` A/A calibration result verified for strict `0/299` zero false positives (`#4791`).
    pub aa_evidence: Option<IntraBinaryAaResult>,
    /// Optional planned hypothesis count `m` for confirmatory block-floor verification (defaults to `DEFAULT_PLANNED_HYPOTHESES`).
    pub planned_claims: Option<usize>,
    /// Optional additional variance floor. The persisted minimum always applies.
    pub variance_blocks: Option<u32>,
    /// Exact reproduction command stamped into the report and `HostIdentity`.
    pub reproduction_command: String,
}

impl Default for Baseline0Request {
    fn default() -> Self {
        Self {
            candidate_version: env!("CARGO_PKG_VERSION").to_owned(),
            commit: None,
            calibration_config: None,
            dry_run: false,
            allow_dev_slot: false,
            allow_userspace_shaper: false,
            lock_path: None,
            archive_dir: None,
            checkpoint_out: None,
            brief_out: None,
            json_out: None,
            foxhound_base_bin: None,
            foxhound_peak_bin: None,
            collie_base_bin: None,
            collie_peak_bin: None,
            registry_dir: None,
            workspace_root: None,
            proving_ground_bin: None,
            // Warm browsers have different engine reuse boundaries across Core adapters.
            lifecycle: LifecycleKind::Cold,
            aa_evidence: None,
            planned_claims: None,
            variance_blocks: None,
            reproduction_command: "just bench baseline-0".to_owned(),
        }
    }
}

/// Complete JSON report produced by `just bench baseline-0`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Baseline0Report {
    /// Schema version (`goodfetch-bench.baseline-0.v1`).
    pub schema_version: String,
    /// Whether this run used `--dry-run` fixture trials.
    pub dry_run: bool,
    /// Git commit SHA anchored by this Baseline 0 run.
    pub commit: String,
    /// Execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Publishability (`true` only under valid `strict-exclusive` non-dry-run).
    pub publishable: bool,
    /// Active calibrated configuration used for this campaign.
    pub calibration: CalibrationConfig,
    /// Executed Layers 1–3 campaign plan.
    pub plan: Baseline0CampaignPlan,
    /// Frozen Layer 3 claims and block keys across all product and latency profiles.
    pub claims_manifest: ClaimsManifest,
    /// Summary of captured Layer 1 and Layer 2 artifacts.
    pub captured_layers: CapturedLayerArtifacts,
    /// Complete host identity card.
    pub host: HostIdentity,
    /// Automated self-check verdict (`0` `invalidated_host`, `100%` `same_work` + oracle).
    pub self_check: Baseline0SelfCheck,
    /// Fail-closed `release-gate` decision (including non-empty `baseline_established`).
    pub release_gate: ReleaseGateDecision,
    /// Internal Innovation Brief ranking Foxhound and Collie bottlenecks.
    pub innovation_brief: InnovationBrief,
    /// Rendered Baseline 0 Markdown report (includes verbatim reproduction command).
    pub report_markdown: String,
    /// Embedded Layer 1 smoke reproduction command extracted from `report_markdown`.
    pub smoke_reproduction_command: String,
    /// Optional private archive bundle manifest if `--archive-dir` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<PrivateArchiveBundle>,
    /// Optional E-Divisive checkpoint emitted if `--checkpoint-out` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<EDivisiveCheckpoint>,
}

/// Builds the deterministic Layers 1–3 Baseline 0 campaign plan from `calibration`
/// and `req`.
#[must_use]
pub fn plan_baseline_0_campaign(
    calibration: &CalibrationConfig,
    req: &Baseline0Request,
) -> Baseline0CampaignPlan {
    let bricks = all_bricks();
    let layer1_families = baseline_0_layer1_families();
    let layer1_brick_count = bricks.iter().filter(|b| !b.opt_in_scale).count();
    let layer1_opt_in_scale_brick_count = bricks.iter().filter(|b| b.opt_in_scale).count();
    let network_shaper = if req.allow_userspace_shaper {
        NetworkShaperMode::ProvingGroundUserSpace
    } else {
        NetworkShaperMode::KernelTcNetem
    };
    Baseline0CampaignPlan {
        layer1_families,
        layer1_brick_count,
        layer1_opt_in_scale_brick_count,
        layer1_mode: MeasurementMode::Both,
        layer2_foxhound_features: BASELINE_0_FOXHOUND_ABLATION_FEATURES,
        layer2_collie_controls: BASELINE_0_COLLIE_ABLATION_CONTROLS,
        layer2_collie_pages: vec!["/plain".to_owned(), "/ads".to_owned()],
        layer2_extraction_templates: BASELINE_0_EXTRACTION_TEMPLATES,
        layer2_open_loop_targets: OpenLoopTarget::all()
            .iter()
            .map(|t| t.label().to_owned())
            .collect(),
        layer3_tier: CampaignTier::Core,
        layer3_lifecycle: req.lifecycle,
        layer3_scenarios: BASELINE_0_LAYER3_SCENARIOS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        layer3_axes: selected_axis_pairs(false),
        layer3_network_profiles: NetworkLatencyProfile::BASELINE_0_PROFILES.to_vec(),
        layer3_blocks: if req.dry_run && req.calibration_config.is_none() {
            calibration.blocks.max(MIN_CONFIRMATORY_CALIBRATION_BLOCKS)
        } else {
            calibration.blocks
        },
        network_shaper,
    }
}

/// Fail-closed plan verification errors for `#4179` Baseline 0 campaign plans (`#4791`).
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Baseline0PlanError {
    /// Calibration configuration is uncalibrated (`calibrated = false`) or invalid.
    #[error("Baseline 0 plan requires a valid calibrated config: {detail}")]
    UncalibratedOrInvalidConfig {
        /// Validation or uncalibrated diagnostic.
        detail: String,
    },
    /// Supplied `#4178` A/A calibration evidence failed strict `0/299` verification.
    #[error(transparent)]
    CalibrationPlan(#[from] CalibrationPlanError),
    /// Planned Layer 3 block count falls short of `max(12, confirmatory_block_floor(m, alpha), variance_blocks)`.
    #[error(
        "Baseline 0 Layer 3 paired blocks B={planned} < required {required} (min=12, claims_floor={claims_floor}, variance_blocks={variance_blocks})"
    )]
    InsufficientPlanBlocks {
        /// Planned paired block count.
        planned: u32,
        /// Required effective block floor.
        required: u32,
        /// Floor from `ceil(log2(2m / alpha))` for the planned claims.
        claims_floor: u32,
        /// Variance-sized paired block requirement.
        variance_blocks: u32,
    },
}

/// Verifies strict `#4179` Baseline 0 campaign plan requirements against `#4178`
/// calibration evidence (`#4791`):
/// - `calibration` is valid and `calibrated == true`
/// - persisted and supplemental A/A evidence satisfy the same strict `0/299`
///   and fixed-parameter checks
/// - both `plan.layer3_blocks` and `calibration.blocks` are
///   `>= max(12, ceil(log2(2 * planned_claims / alpha)), variance_blocks)`
///
/// Returns the required effective paired-block floor on success.
///
/// # Errors
///
/// Returns [`Baseline0PlanError`] if any strict calibration or block-floor invariant fails.
pub fn verify_baseline_0_campaign_plan(
    plan: &Baseline0CampaignPlan,
    calibration: &CalibrationConfig,
    aa: Option<&IntraBinaryAaResult>,
    planned_claims: usize,
    variance_blocks: u32,
) -> Result<u32, Baseline0PlanError> {
    let variance_blocks = variance_blocks.max(calibration.variance_blocks.unwrap_or_default());
    let claims_floor = u32::try_from(confirmatory_block_floor(planned_claims, calibration.alpha))
        .unwrap_or(u32::MAX);
    let required = MIN_CONFIRMATORY_CALIBRATION_BLOCKS
        .max(claims_floor)
        .max(variance_blocks);
    let planned = plan.layer3_blocks.min(calibration.blocks);
    if calibration.calibrated && planned < required {
        return Err(Baseline0PlanError::InsufficientPlanBlocks {
            planned,
            required,
            claims_floor,
            variance_blocks,
        });
    }
    calibration.require_calibrated().map_err(|err| {
        Baseline0PlanError::UncalibratedOrInvalidConfig {
            detail: err.to_string(),
        }
    })?;
    if let Some(aa_result) = aa {
        verify_aa_zero_of_299(aa_result)?;
        verify_aa_parameters(
            aa_result,
            calibration,
            RopeMarginClass::ThroughputMemoryCost,
        )?;
    }
    check_inference_resolution(
        plan.layer3_blocks as usize,
        planned_claims,
        calibration.alpha,
    )
    .map_err(|detail| Baseline0PlanError::UncalibratedOrInvalidConfig { detail })?;
    Ok(required)
}

/// Runs `just bench baseline-0` on the native [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on lock contention, missing `tc netem` capability,
/// quiet-host breach, or I/O failure.
pub fn run_baseline_0(req: &Baseline0Request) -> Result<Baseline0Report, MicroError> {
    let backend = native_backend();
    run_baseline_0_with_backend(req, backend.as_ref())
}

/// Runs `just bench baseline-0` using an injected [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on invalid calibration config, lock contention,
/// missing `tc netem` capability, quiet-host breach, or I/O failure.
#[expect(
    clippy::too_many_lines,
    reason = "Baseline 0 orchestrator keeps host session, Layers 1-3 dispatch, self-checks, release-gate, archive, checkpoint, and Innovation Brief cohesive"
)]
pub fn run_baseline_0_with_backend(
    req: &Baseline0Request,
    backend: &dyn HostBackend,
) -> Result<Baseline0Report, MicroError> {
    let calibration = match req.calibration_config.as_deref() {
        Some(path) => load_calibration_from_path(path)
            .map_err(|err| MicroError::InvalidArgument(err.to_string()))?,
        None => load_builtin_calibration(),
    };
    let plan = plan_baseline_0_campaign(&calibration, req);
    let ledger = req
        .archive_dir
        .as_ref()
        .map(|dir| dir.join("trials.ndjson"));
    let plan_path = ledger
        .as_ref()
        .or(req.json_out.as_ref())
        .map(|path| path.with_extension("claims.json"));
    if let Some(path) = &plan_path
        && [&req.json_out, &req.brief_out, &req.checkpoint_out]
            .into_iter()
            .flatten()
            .any(|out| out == path || Some(out) == ledger.as_ref())
    {
        return Err(MicroError::InvalidArgument(
            "Baseline 0 output conflicts with the Layer 3 ledger or frozen plan".to_owned(),
        ));
    }
    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    if !req.dry_run && execution_class == ExecutionClass::StrictExclusive {
        let planned_claims = req.planned_claims.unwrap_or(DEFAULT_PLANNED_HYPOTHESES);
        let variance_blocks = req
            .variance_blocks
            .or(calibration.variance_blocks)
            .unwrap_or(calibration.blocks);
        verify_baseline_0_campaign_plan(
            &plan,
            &calibration,
            req.aa_evidence.as_ref(),
            planned_claims,
            variance_blocks,
        )
        .map_err(|err| MicroError::InvalidArgument(err.to_string()))?;
    }

    // Fail closed upfront: never emit milestone checkpoints from dry-run or non-publishable runs (#4448).
    if let Some(checkpoint_path) = req.checkpoint_out.as_deref() {
        if req.dry_run {
            return Err(MicroError::InvalidArgument(format!(
                "refusing to emit milestone checkpoint to `{}` during --dry-run (dry-run fixtures must never pollute longitudinal Performance series)",
                checkpoint_path.display()
            )));
        }
        if !execution_class.publishable() {
            return Err(MicroError::InvalidArgument(format!(
                "refusing to emit milestone checkpoint to `{}` under non-publishable execution class `{}`",
                checkpoint_path.display(),
                execution_class.label()
            )));
        }
    }

    let workspace_root = req
        .workspace_root
        .clone()
        .unwrap_or_else(default_workspace_root);
    let commit = req
        .commit
        .clone()
        .unwrap_or_else(|| resolve_git_head_sha(&workspace_root));

    // Verify split Foxhound + Collie shipped binaries BEFORE opening the timed
    // session or running Layers 1-2 so missing/dirty/reused executables fail
    // closed immediately (`#4179`).
    let verified_shipped_binaries = if req.dry_run {
        None
    } else {
        Some(verify_baseline_0_shipped_binaries(
            req,
            &commit,
            execution_class.publishable(),
        )?)
    };

    let mut session = open_host_session(
        &HostSessionParams {
            lock_label: "baseline-0",
            execution_class,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            lock_already_held: false,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: plan.network_shaper,
            quiet_cores: &[],
            lock_path: req.lock_path.as_deref(),
            build_profile: "auto",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;
    if let Some(verified) = &verified_shipped_binaries {
        verified.record_into_host(&mut session.host_identity);
    }

    let outputs = if req.dry_run {
        LiveLayerOutputs {
            layer1_micro: Vec::new(),
            layer2_ablation: Vec::new(),
            layer2_extraction: None,
            layer2_open_loop: None,
            layer3_trials: synthesize_baseline_0_layer3_trials(
                &commit,
                &session.host_identity,
                &plan,
            )?,
            layer3_claims_manifest: None,
        }
    } else {
        execute_live_baseline_0_layers(req, backend, &plan)?
    };

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&outputs.layer3_trials, &rate_card)?;

    let required_families = baseline_0_required_families();
    let gate_calibration = if req.dry_run && req.calibration_config.is_none() {
        let mut dry_cal = calibration.clone();
        dry_cal.calibrated = true;
        dry_cal.blocks = plan.layer3_blocks;
        dry_cal.aa_replicates_tested = Some(AA_CALIBRATION_REPLICATES);
        dry_cal.aa_false_positives = Some(0);
        dry_cal.aa_zero_false_positives_met = Some(true);
        "baseline-0-dry-run-fixture".clone_into(&mut dry_cal.source);
        dry_cal
    } else {
        calibration.clone()
    };
    let gate_input = build_baseline_0_release_gate_input(
        &req.candidate_version,
        required_families,
        outputs.layer3_trials.clone(),
        outputs.layer3_claims_manifest.clone(),
        rate_card,
        gate_calibration,
    );
    let release_gate =
        evaluate_release_gate_in_workspace(&gate_input, ReleaseGateMode::Release, &workspace_root);
    let self_check =
        run_baseline_0_self_checks(&outputs.layer3_trials, &release_gate, execution_class);
    let innovation_brief = render_innovation_brief(&views);

    let smoke_reproduction_command = BASELINE_0_SMOKE_REPRODUCTION_COMMAND.to_owned();
    let report_markdown = render_baseline_0_markdown(
        &commit,
        &session.host_identity,
        &plan,
        &calibration,
        &self_check,
        &release_gate,
        &smoke_reproduction_command,
    );

    if let Some(brief_path) = req.brief_out.as_deref() {
        write_text_file(brief_path, &innovation_brief.markdown, "innovation-brief")?;
    }

    let publishable = !req.dry_run
        && execution_class.publishable()
        && session.host_identity.is_publishable()
        && self_check.passed;
    let checkpoint = if let Some(checkpoint_path) = req.checkpoint_out.as_deref() {
        if !publishable {
            return Err(MicroError::InvalidArgument(format!(
                "refusing to emit milestone checkpoint to `{}` because Baseline 0 run is not publishable (dry_run={}, execution_class={}, self_check_passed={})",
                checkpoint_path.display(),
                req.dry_run,
                execution_class.label(),
                self_check.passed
            )));
        }
        let metrics = extract_checkpoint_metrics(&views)?;
        Some(emit_edivisive_checkpoint(
            checkpoint_path,
            &commit,
            &session.host_identity,
            &workspace_root,
            metrics,
            publishable,
        )?)
    } else {
        None
    };

    let captured_layers = outputs.summary();
    let mut report = Baseline0Report {
        schema_version: BASELINE_0_REPORT_SCHEMA_VERSION.to_owned(),
        dry_run: req.dry_run,
        commit,
        execution_class,
        publishable,
        calibration: calibration.clone(),
        plan,
        claims_manifest: gate_input.claims_manifest.unwrap_or_default(),
        captured_layers,
        host: session.host_identity,
        self_check,
        release_gate,
        innovation_brief,
        report_markdown,
        smoke_reproduction_command,
        archive: None,
        checkpoint,
    };

    if let Some(archive_dir) = req.archive_dir.as_deref() {
        let bundle = write_private_archive_bundle(
            archive_dir,
            &report,
            &outputs.layer3_trials,
            &calibration,
        )?;
        persist_layer_artifacts(archive_dir, &outputs)?;
        report.archive = Some(bundle);
    } else if let Some(path) = plan_path.as_deref() {
        write_pretty_json(
            Some(path),
            &report.claims_manifest,
            "Baseline 0 campaign plan",
        )?;
    }

    write_pretty_json(req.json_out.as_deref(), &report, "Baseline0Report")?;
    Ok(report)
}

/// Evaluates automated Baseline 0 artifact self-checks:
/// - Zero `invalidated_host` blocks in retained `strict-exclusive` data
/// - `100%` `same_work_ok` and `oracle_ok` on active comparative Layer 3 trials
/// - No campaign-wide contamination, including during descriptive observations
/// - `release-gate` passed with non-empty `baseline_established` output
#[must_use]
pub fn run_baseline_0_self_checks(
    trials: &[Layer3TrialRecord],
    release_gate: &ReleaseGateDecision,
    execution_class: ExecutionClass,
) -> Baseline0SelfCheck {
    let mut failures = Vec::new();
    let invalidated_host_count = trials
        .iter()
        .filter(|r| {
            r.is_active() && matches!(r.invalidation, InvalidationState::InvalidatedHost { .. })
        })
        .count();
    let zero_invalidated_host_blocks =
        execution_class != ExecutionClass::StrictExclusive || invalidated_host_count == 0;
    if !zero_invalidated_host_blocks {
        failures.push(format!(
            "found {invalidated_host_count} invalidated_host block(s) in strict-exclusive data"
        ));
    } else if let Some(trial) = trials.iter().find(|r| r.invalidates_campaign()) {
        failures.push(format!(
            "campaign invalidated during {}/{} block {} ({}, {} surviving children)",
            trial.key.arm,
            trial.family,
            trial.key.block,
            trial.delivery_invalidation().label(),
            trial.surviving_children
        ));
    }

    let active: Vec<_> = trials
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive())
        .collect();
    let same_work_failures = active.iter().filter(|r| !r.same_work_ok).count();
    let all_same_work_ok = !active.is_empty() && same_work_failures == 0;
    if !all_same_work_ok {
        failures.push(format!(
            "same_work verification failed on {same_work_failures} of {} active trial(s)",
            active.len()
        ));
    }

    let oracle_failures = active.iter().filter(|r| !r.oracle_ok).count();
    let all_oracle_ok = !active.is_empty() && oracle_failures == 0;
    if !all_oracle_ok {
        failures.push(format!(
            "independent oracle verification failed on {oracle_failures} of {} active trial(s)",
            active.len()
        ));
    }

    let release_gate_passed = release_gate.decision == ReleaseGateDecisionKind::Pass;
    if !release_gate_passed {
        failures.push(format!(
            "release-gate did not pass (decision={:?}, {} blocking reason(s))",
            release_gate.decision,
            release_gate.blocking_reasons.len()
        ));
    }

    let baseline_established_non_empty = release_gate
        .baseline_established
        .as_ref()
        .is_some_and(|b| b.verified_cells > 0 && !b.products.is_empty() && !b.families.is_empty());
    if !baseline_established_non_empty {
        failures
            .push("release-gate emitted empty or missing baseline_established output".to_owned());
    }

    Baseline0SelfCheck {
        passed: failures.is_empty(),
        zero_invalidated_host_blocks,
        all_same_work_ok,
        all_oracle_ok,
        release_gate_passed,
        baseline_established_non_empty,
        failures,
    }
}

/// Writes the complete private Baseline 0 archival bundle to `archive_dir`
/// (intended for `goodfetch/local-controlled-reports`, per ADRs 0025 and 0134).
///
/// # Errors
///
/// Returns [`MicroError`] on I/O or serialization failure.
#[expect(
    clippy::disallowed_methods,
    reason = "writes private archive bundle directories synchronously from baseline-0"
)]
pub fn write_private_archive_bundle(
    archive_dir: &Path,
    report: &Baseline0Report,
    trials: &[Layer3TrialRecord],
    calibration: &CalibrationConfig,
) -> Result<PrivateArchiveBundle, MicroError> {
    std::fs::create_dir_all(archive_dir).map_err(|source| MicroError::Io {
        context: format!(
            "creating private archive directory `{}`",
            archive_dir.display()
        ),
        source,
    })?;

    let trials_ndjson = archive_dir.join("trials.ndjson");
    let claims_json = trials_ndjson.with_extension("claims.json");
    write_pretty_json(
        Some(&claims_json),
        &report.claims_manifest,
        "trials.claims.json",
    )?;
    let ndjson = serialize_ndjson(trials).map_err(|source| MicroError::Json {
        context: "serializing Baseline 0 NDJSON trials".to_owned(),
        source,
    })?;
    write_text_file(&trials_ndjson, &ndjson, "trials.ndjson")?;

    let calibration_toml = archive_dir.join("calibration.toml");
    save_calibration_to_path(&calibration_toml, calibration)
        .map_err(|err| MicroError::InvalidArgument(err.to_string()))?;

    let host_identity_json = archive_dir.join("host-identity.json");
    write_pretty_json(
        Some(&host_identity_json),
        &report.host,
        "host-identity.json",
    )?;

    let host_identity_md = archive_dir.join("host-identity.md");
    write_text_file(
        &host_identity_md,
        &report.host.render_markdown(),
        "host-identity.md",
    )?;

    let report_md = archive_dir.join("report.md");
    write_text_file(&report_md, &report.report_markdown, "report.md")?;

    let innovation_brief_md = archive_dir.join("innovation-brief.md");
    write_text_file(
        &innovation_brief_md,
        &report.innovation_brief.markdown,
        "innovation-brief.md",
    )?;

    let manifest_json = archive_dir.join("archive-manifest.json");
    let bundle = PrivateArchiveBundle {
        archive_dir: archive_dir.to_path_buf(),
        trials_ndjson,
        claims_json,
        calibration_toml,
        host_identity_json,
        host_identity_md,
        report_md,
        innovation_brief_md,
        manifest_json: manifest_json.clone(),
        public_claims_on_main: false,
    };
    write_pretty_json(Some(&manifest_json), &bundle, "archive-manifest.json")?;

    Ok(bundle)
}

fn persist_layer_artifacts(
    archive_dir: &Path,
    outputs: &LiveLayerOutputs,
) -> Result<(), MicroError> {
    if !outputs.layer1_micro.is_empty() {
        write_pretty_json(
            Some(&archive_dir.join("layer1-micro.json")),
            &outputs.layer1_micro,
            "layer1-micro.json",
        )?;
    }
    if !outputs.layer2_ablation.is_empty() {
        write_pretty_json(
            Some(&archive_dir.join("layer2-ablation.json")),
            &outputs.layer2_ablation,
            "layer2-ablation.json",
        )?;
    }
    if let Some(extraction) = &outputs.layer2_extraction {
        write_pretty_json(
            Some(&archive_dir.join("layer2-extraction.json")),
            extraction,
            "layer2-extraction.json",
        )?;
    }
    if let Some(open_loop) = &outputs.layer2_open_loop {
        write_pretty_json(
            Some(&archive_dir.join("layer2-open-loop.json")),
            open_loop,
            "layer2-open-loop.json",
        )?;
    }
    Ok(())
}

/// Detects the host fingerprint matching `xtask/src/perf/reference_cache.rs::HostFingerprint::detect`
/// (`cpu_model`, `uname -sr` kernel, `rustc --version`, and `goodfetch-ci:<16-hex>` digest of
/// `ci/image/Containerfile` or `"none"`).
#[must_use]
pub fn detect_edivisive_fingerprint(
    host: &HostIdentity,
    workspace_root: &Path,
) -> EDivisiveHostFingerprint {
    let kernel = command_stdout("uname", &["-sr"]).unwrap_or_else(|| host.hard.kernel.clone());
    let rustc_version =
        command_stdout("rustc", &["--version"]).unwrap_or_else(|| "unknown".to_owned());
    let ci_image_digest = detect_ci_image_digest(workspace_root);
    EDivisiveHostFingerprint {
        cpu_model: host.hard.cpu_model.clone(),
        kernel,
        rustc_version,
        ci_image_digest,
    }
}

/// Computes `goodfetch-ci:<16-hex-sha256>` of `ci/image/Containerfile` matching
/// `xtask/src/perf/reference_cache.rs::detect_ci_image_digest` (returns `"none"` if absent).
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "reads ci/image/Containerfile synchronously to match xtask HostFingerprint::detect"
)]
pub fn detect_ci_image_digest(workspace_root: &Path) -> String {
    let containerfile = workspace_root.join("ci/image/Containerfile");
    let Ok(bytes) = std::fs::read(&containerfile) else {
        return "none".to_owned();
    };
    let digest = sha256_bytes(&bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("goodfetch-ci:{hex}")
}

/// Appends one schema-v1 E-Divisive `milestone` checkpoint JSONL line to `path`
/// matching `xtask/src/perf/checkpoint_series.rs::Checkpoint`.
///
/// Fails closed with [`MicroError::InvalidArgument`] whenever `publishable` is
/// `false` so non-publishable or `--dry-run` executions never write a milestone
/// record into a longitudinal `Performance series` store (`#4448`).
///
/// # Errors
///
/// Returns [`MicroError`] when `publishable` is `false`, or on I/O or serialization failure.
#[expect(
    clippy::disallowed_methods,
    reason = "appends E-Divisive checkpoint JSONL line synchronously to host-local file"
)]
pub fn emit_edivisive_checkpoint(
    path: &Path,
    commit: &str,
    host: &HostIdentity,
    workspace_root: &Path,
    metrics: BTreeMap<String, f64>,
    publishable: bool,
) -> Result<EDivisiveCheckpoint, MicroError> {
    if !publishable {
        return Err(MicroError::InvalidArgument(format!(
            "refusing to emit milestone checkpoint to `{}` for a non-publishable run",
            path.display()
        )));
    }
    let checkpoint = EDivisiveCheckpoint {
        schema_version: EDIVISIVE_CHECKPOINT_SCHEMA_VERSION,
        commit: commit.to_owned(),
        recorded_at: format_utc_now(),
        kind: EDivisiveCheckpointKind::Milestone,
        fingerprint: detect_edivisive_fingerprint(host, workspace_root),
        metrics,
    };

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
            context: format!("creating checkpoint directory `{}`", parent.display()),
            source,
        })?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| MicroError::Io {
            context: format!("opening `{}` for checkpoint append", path.display()),
            source,
        })?;
    let line = serde_json::to_string(&checkpoint).map_err(|source| MicroError::Json {
        context: "serializing E-Divisive checkpoint JSONL line".to_owned(),
        source,
    })?;
    writeln!(file, "{line}").map_err(|source| MicroError::Io {
        context: format!("appending E-Divisive checkpoint to `{}`", path.display()),
        source,
    })?;
    Ok(checkpoint)
}

/// Extracts the verbatim reproduction command embedded inside a rendered
/// Baseline 0 Markdown report under `## Reproduction Command`.
#[must_use]
pub fn extract_reproduction_command(report_markdown: &str) -> Option<String> {
    let section = report_markdown.split("## Reproduction Command").nth(1)?;
    let after_open = section.split("```bash\n").nth(1)?;
    let cmd = after_open.split("```").next()?.trim();
    (!cmd.is_empty()).then(|| cmd.to_owned())
}

/// Parses and validates a verbatim Layer 1 smoke reproduction command extracted
/// from a Baseline 0 report (`#4180` AC3).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if the command is empty or does not
/// target `bench micro`.
pub fn parse_smoke_reproduction_command(command: &str) -> Result<Vec<String>, MicroError> {
    let tokens: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
    if tokens.len() < 4 || tokens[0] != "just" || tokens[1] != "bench" || tokens[2] != "micro" {
        return Err(MicroError::InvalidArgument(format!(
            "reproduction command must begin with `just bench micro <brick>`, got `{command}`"
        )));
    }
    Ok(tokens)
}

/// Renders the internal Baseline 0 Innovation Brief ranking Foxhound and Collie
/// bottlenecks by `CPU·s`, `RAM·GB·s`, `$/1,000 verified results`, and
/// on-CPU/off-CPU share (`#4180` AC4).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "trial counts fit cleanly in f64"
)]
pub fn render_innovation_brief(views: &[CellThreePlusOneViews]) -> InnovationBrief {
    let mut rows = Vec::new();
    for view in views {
        if view.is_descriptive()
            || !view.invalidation.is_valid()
            || !matches!(view.arm.as_str(), "foxhound" | "collie")
            || view.product != view.arm
            || view.blocks_total == 0
            || view.view1_raw.verified_results == 0
            || view.view1_raw.true_window_seconds <= 0.0
        {
            continue;
        }
        // The views already bind each cost to the exact workload, build,
        // lifecycle and network. Missing client or service samples stay unranked.
        let (Some(cpu), Some(ram), Some(cost)) = (
            view.view2_per_verified.cpu_seconds_per_verified,
            view.view2_per_verified.ram_gb_seconds_per_verified,
            view.view4_compute_density.usd_per_1k_verified.as_usd(),
        ) else {
            continue;
        };
        let verified = view.view1_raw.verified_results as f64;
        let blocks = view.blocks_total as f64;
        let mean_cpu = cpu * verified / blocks;
        let mean_ram_gb_s = ram * verified / blocks;
        let on_cpu_share = cpu * verified / view.view1_raw.true_window_seconds;
        let off_cpu_share = Metric::Missing(MissingReason::NotInstrumented {});
        rows.push(InnovationBottleneckRow {
            rank: 0,
            product: view.product.clone(),
            family: view.family.clone(),
            cell: baseline_cell_key(view),
            cpu_seconds: mean_cpu,
            ram_gb_seconds: mean_ram_gb_s,
            compute_density_usd_per_1k: cost,
            on_cpu_share,
            off_cpu_share,
        });
    }

    rows.sort_by(|a, b| {
        b.compute_density_usd_per_1k
            .total_cmp(&a.compute_density_usd_per_1k)
            .then_with(|| b.cpu_seconds.total_cmp(&a.cpu_seconds))
            .then_with(|| b.ram_gb_seconds.total_cmp(&a.ram_gb_seconds))
            .then_with(|| a.product.cmp(&b.product))
            .then_with(|| a.family.cmp(&b.family))
            .then_with(|| a.cell.cmp(&b.cell))
    });
    for (idx, row) in rows.iter_mut().enumerate() {
        row.rank = idx + 1;
    }

    let mut md = String::from("# Baseline 0 Innovation Brief (Internal)\n\n");
    md.push_str("Only comparable cells with fully measured resource costs are ranked. CPU and memory are means per block.\n\n");
    md.push_str(
        "| Rank | Product | Family | Cell | CPU·s | RAM·GB·s | $/1,000 verified | On-CPU % | Off-CPU % |\n",
    );
    md.push_str("|---:|---|---|---|---:|---:|---:|---:|---:|\n");
    for row in &rows {
        let off_cpu_display = row.off_cpu_share.copied_value().map_or_else(
            || row.off_cpu_share.status_label().to_owned(),
            |v| format!("{:.1}%", v * 100.0),
        );
        let _ = writeln!(
            md,
            "| {} | {} | {} | `{}` | {:.4} | {:.4} | ${:.6} | {:.1}% | {} |",
            row.rank,
            row.product,
            row.family,
            row.cell,
            row.cpu_seconds,
            row.ram_gb_seconds,
            row.compute_density_usd_per_1k,
            row.on_cpu_share * 100.0,
            off_cpu_display,
        );
    }

    InnovationBrief {
        ranked_bottlenecks: rows,
        markdown: md,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "live Layers 1-3 dispatcher keeps all four locked layer invocations cohesive under the outer host lock"
)]
fn execute_live_baseline_0_layers(
    req: &Baseline0Request,
    backend: &dyn HostBackend,
    plan: &Baseline0CampaignPlan,
) -> Result<LiveLayerOutputs, MicroError> {
    // Layer 1: all registered atomic families, --mode both (outer baseline-0 holds the host lock).
    let mut layer1_micro = Vec::with_capacity(plan.layer1_families.len());
    for family in &plan.layer1_families {
        let micro_req = MicroRunRequest {
            target: family.clone(),
            mode: MeasurementMode::Both,
            allow_dev_slot: req.allow_dev_slot,
            allow_invalidated_artifact: false,
            page_cache: PageCacheMode::Unchanged,
            valgrind_policy: ValgrindPolicy::Auto,
            profile: false,
            json_out: None,
            scale_override: None,
            quiet_cores: Vec::new(),
            lock_path: req.lock_path.clone(),
            counted_worker_bin: None,
            dhat_worker_bin: None,
            worker_rebuild_policy: WorkerRebuildPolicy::AutoRebuild,
            wall_worker_bin: None,
            valgrind_bin: None,
            valgrind_container_image: None,
            build_profile: Some("auto".to_owned()),
            reproduction_command: format!("just bench micro {family} --mode both"),
        };
        layer1_micro.push(run_micro_with_backend_locked(&micro_req, backend, true)?);
    }

    // Layer 2: Foxhound 12 features + Collie 6 controls + 5-template extraction + open-loop.
    let mut layer2_ablation = Vec::with_capacity(2);
    for product in [AblationProduct::Foxhound, AblationProduct::Collie] {
        let ablation_request = AblationRequest {
            product,
            feature: None,
            mode: MeasurementMode::Both,
            dry_run: false,
            allow_dev_slot: req.allow_dev_slot,
            allow_invalidated_artifact: false,
            page_cache: PageCacheMode::Unchanged,
            valgrind_policy: ValgrindPolicy::Auto,
            pages: 10,
            warmup_iterations: crate::ablation::DEFAULT_ABLATION_WARMUP_ITERATIONS,
            seed: 4170,
            quiet_cores: Vec::new(),
            lock_path: req.lock_path.clone(),
            proving_ground_bin: None,
            proving_ground_addr: None,
            valgrind_bin: None,
            valgrind_container_image: None,
            browsers_path: None,
            goodfetch_home: None,
            default_goodfetch_home: None,
            reproduction_command: format!("just bench ablation --product {}", product.label()),
            json_out: None,
        };
        layer2_ablation.push(run_ablation_with_backend_locked(
            &ablation_request,
            backend,
            true,
        )?);
    }

    let extraction_request = ExtractionRequest {
        seed: DEFAULT_CORPUS_SEED,
        pages_per_template: DEFAULT_PAGES_PER_TEMPLATE,
        local_corpus: None,
        webmainbench: None,
        wcxb_manifest: None,
        include_article_paragraphs: true,
        proving_ground_bin: None,
        proving_ground_addr: None,
        include_naive_baseline: true,
        execution_class: if req.allow_dev_slot {
            ExecutionClass::DevIsolated
        } else {
            ExecutionClass::StrictExclusive
        },
        allow_invalidated_artifact: false,
        quiet_cores: Vec::new(),
        lock_path: req.lock_path.clone(),
        build_profile: "auto".to_owned(),
        reproduction_command: "just bench extraction".to_owned(),
        json_out: None,
    };
    let layer2_extraction = Some(run_extraction_with_backend_locked(
        &extraction_request,
        backend,
        true,
    )?);

    let open_loop_request = OpenLoopRequest {
        target: None,
        schedule: ArrivalSchedule::ConstantRate {
            rate_per_sec: 100.0,
        },
        requests_per_trial: 300,
        trials: 2,
        concurrency: 4,
        execution_class: if req.allow_dev_slot {
            ExecutionClass::DevIsolated
        } else {
            ExecutionClass::StrictExclusive
        },
        allow_invalidated_artifact: false,
        quiet_cores: Vec::new(),
        lock_path: req.lock_path.clone(),
        build_profile: "auto".to_owned(),
        reproduction_command: "just bench open-loop".to_owned(),
        json_out: None,
    };
    let layer2_open_loop = Some(run_open_loop_with_backend_locked(
        &open_loop_request,
        backend,
        true,
    )?);

    // Layer 3: --tier core split by product (Foxhound vs Collie) across 0 / 20 / 100 / 300 ms profiles.
    let (layer3_trials, layer3_claims_manifest) =
        execute_live_layer3_profiles(req, backend, plan, true)?;

    Ok(LiveLayerOutputs {
        layer1_micro,
        layer2_ablation,
        layer2_extraction,
        layer2_open_loop,
        layer3_trials,
        layer3_claims_manifest,
    })
}

/// Verified shipped `Base`/`Peak` executables for both Foxhound and Collie
/// products in a Baseline 0 campaign (`#4179`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Baseline0ShippedBinaries {
    /// Verified shipped Foxhound `Base`/`Peak` binaries.
    pub foxhound: ShippedBinariesMetadata,
    /// Verified shipped Collie `Base`/`Peak` binaries.
    pub collie: ShippedBinariesMetadata,
}

impl Baseline0ShippedBinaries {
    /// Records verified per-product shipped binary versions into
    /// `host.soft.pinned_versions`.
    pub fn record_into_host(&self, host: &mut HostIdentity) {
        for (key, entry) in [
            ("shipped-foxhound-base-bin", self.foxhound.base.as_ref()),
            ("shipped-foxhound-peak-bin", self.foxhound.peak.as_ref()),
            ("shipped-collie-base-bin", self.collie.base.as_ref()),
            ("shipped-collie-peak-bin", self.collie.peak.as_ref()),
        ] {
            if let Some(verified) = entry {
                let pgo_label = verified
                    .build_info
                    .pgo_corpus_sha256
                    .as_deref()
                    .unwrap_or("none");
                host.soft.pinned_versions.insert(
                    key.to_owned(),
                    format!(
                        "{} (profile={}, allocator={}, pgo={pgo_label}, dirty={})",
                        verified.build_info.commit_sha,
                        verified.build_info.profile,
                        verified.build_info.allocator,
                        verified.build_info.tree_dirty
                    ),
                );
            }
        }
    }
}

/// Verifies the split Foxhound and Collie `--*-base-bin`/`--*-peak-bin`
/// executables before a live Baseline 0 campaign executes (`#4179`).
///
/// Every supplied executable must report its assigned Product and the
/// workspace version, including in `dev-isolated` mode.
///
/// In `publishable` (`strict-exclusive`) mode, all four shipped Linux musl
/// executables are mandatory, must pass [`verify_requested_shipped_binaries`],
/// and Foxhound and Collie executables must not reuse the same path or
/// SHA-256 content digest.
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if a required binary is missing,
/// fails `--version` or `--build-info-json` verification, or reuses an executable across
/// axes or products.
pub fn verify_baseline_0_shipped_binaries(
    req: &Baseline0Request,
    expected_head: &str,
    publishable: bool,
) -> Result<Baseline0ShippedBinaries, MicroError> {
    if publishable {
        for (flag, path) in [
            ("--foxhound-base-bin", req.foxhound_base_bin.as_deref()),
            ("--foxhound-peak-bin", req.foxhound_peak_bin.as_deref()),
            ("--collie-base-bin", req.collie_base_bin.as_deref()),
            ("--collie-peak-bin", req.collie_peak_bin.as_deref()),
        ] {
            if path.is_none() {
                return Err(MicroError::InvalidArgument(format!(
                    "publishable baseline-0 refuses linked fallback: supply a verified shipped Linux musl executable via `{flag}` (or opt into `--allow-dev-slot` for exploratory evidence)"
                )));
            }
        }
    }
    let foxhound = verify_requested_shipped_binaries(
        req.foxhound_base_bin.as_deref(),
        req.foxhound_peak_bin.as_deref(),
        expected_head,
        publishable,
    )?;
    let collie = verify_requested_shipped_binaries(
        req.collie_base_bin.as_deref(),
        req.collie_peak_bin.as_deref(),
        expected_head,
        publishable,
    )?;
    if publishable {
        let foxhound_bins = [
            ("--foxhound-base-bin", foxhound.base.as_ref()),
            ("--foxhound-peak-bin", foxhound.peak.as_ref()),
        ];
        let collie_bins = [
            ("--collie-base-bin", collie.base.as_ref()),
            ("--collie-peak-bin", collie.peak.as_ref()),
        ];
        for (fh_flag, fh_opt) in foxhound_bins {
            let Some(fh) = fh_opt else { continue };
            for (co_flag, co_opt) in collie_bins {
                let Some(co) = co_opt else { continue };
                if fh.path == co.path || (!fh.sha256.is_empty() && fh.sha256 == co.sha256) {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable baseline-0 refuses cross-product binary reuse: `{fh_flag}` (`{}`, {}) and `{co_flag}` (`{}`, {}) share the same executable or content digest",
                        fh.path.display(),
                        fh.sha256,
                        co.path.display(),
                        co.sha256
                    )));
                }
            }
        }
    }
    let version = env!("CARGO_PKG_VERSION");
    collie.require_product(Product::Collie, version)?;
    foxhound.require_product(Product::Foxhound, version)?;
    Ok(Baseline0ShippedBinaries { foxhound, collie })
}

/// Split Foxhound and Collie Layer 3 [`CompareRequest`] pair built for one
/// Baseline 0 network profile so each first-party product receives its own
/// verified shipped `--base-bin`/`--peak-bin` executables without deadlocking
/// under `strict-exclusive` (`#4179`).
#[derive(Clone, Debug)]
pub struct Baseline0Layer3CompareRequests {
    /// Foxhound Layer 3 request (`raw`, `polite`, `extraction`; excludes `collie`).
    pub foxhound: CompareRequest,
    /// Collie Layer 3 request (`browser`; excludes `foxhound`).
    pub collie: CompareRequest,
}

fn is_collie_only_baseline_scenario(scenario: &str) -> bool {
    matches!(scenario, "browser" | "collie")
}

/// Builds the split Foxhound and Collie Layer 3 [`CompareRequest`] pair for
/// one Baseline 0 network profile, partitioning
/// [`Baseline0CampaignPlan::layer3_scenarios`] cleanly without scenario
/// duplication and excluding the sibling first-party product so each call runs
/// under its own verified `--base-bin`/`--peak-bin` (`#4179`).
#[must_use]
pub fn build_baseline_0_layer3_compare_requests(
    req: &Baseline0Request,
    plan: &Baseline0CampaignPlan,
    profile: NetworkLatencyProfile,
    ndjson_dir: &Path,
) -> Baseline0Layer3CompareRequests {
    let foxhound_scenarios: Vec<String> = plan
        .layer3_scenarios
        .iter()
        .filter(|s| !is_collie_only_baseline_scenario(s))
        .cloned()
        .collect();
    let collie_scenarios: Vec<String> = plan
        .layer3_scenarios
        .iter()
        .filter(|s| is_collie_only_baseline_scenario(s))
        .cloned()
        .collect();

    let build_product_req = |product_slug: &str,
                             excluded_sibling: &str,
                             scenarios: Vec<String>,
                             base_bin: Option<PathBuf>,
                             peak_bin: Option<PathBuf>| {
        let netem_flag = if req.allow_userspace_shaper {
            ""
        } else {
            " --netem"
        };
        let scenario_flags = scenarios
            .iter()
            .map(|s| format!("--scenario {s}"))
            .collect::<Vec<_>>()
            .join(" ");
        CompareRequest {
            campaign: format!("baseline-0-{}", profile.proving_ground_arg()),
            tier: plan.layer3_tier,
            competitors: Vec::new(),
            exclude_competitors: vec![excluded_sibling.to_owned()],
            scenarios,
            blocks: plan.layer3_blocks,
            warmup_iterations: crate::compare::DEFAULT_COMPARE_WARMUP_ITERATIONS,
            pages: LAYER3_REQUESTED_PAGES,
            concurrency: LAYER3_REQUESTED_CONCURRENCY,
            lifecycle: plan.layer3_lifecycle,
            include_base_default: false,
            allow_dev_slot: req.allow_dev_slot,
            quiet_cores: Vec::new(),
            allow_invalidated_artifact: false,
            network_profile: profile,
            netem: !req.allow_userspace_shaper,
            seed: DEFAULT_COMPARE_SEED,
            trial_timeout: Duration::from_millis(LAYER3_TIMEOUT_MS),
            redo_ledger: None,
            redo_reason: None,
            collie_ablation: None,
            online_config: None,
            base_bin,
            peak_bin,
            registry_dir: req.registry_dir.clone(),
            workspace_root: req.workspace_root.clone(),
            proving_ground_bin: req.proving_ground_bin.clone(),
            lock_path: req.lock_path.clone(),
            ndjson_out: Some(ndjson_dir.join(format!(
                "layer3-{product_slug}-{}.ndjson",
                profile.proving_ground_arg()
            ))),
            json_out: None,
            reproduction_command: format!(
                "just bench compare --tier core {scenario_flags} --lifecycle {} --blocks {} --network-profile {}{netem_flag}",
                plan.layer3_lifecycle.label(),
                plan.layer3_blocks,
                profile.proving_ground_arg()
            ),
        }
    };

    Baseline0Layer3CompareRequests {
        foxhound: build_product_req(
            "foxhound",
            "collie",
            foxhound_scenarios,
            req.foxhound_base_bin.clone(),
            req.foxhound_peak_bin.clone(),
        ),
        collie: build_product_req(
            "collie",
            "foxhound",
            collie_scenarios,
            req.collie_base_bin.clone(),
            req.collie_peak_bin.clone(),
        ),
    }
}

pub use frozen_layer3::merge_baseline_0_claims_manifests;

/// Builds the [`ReleaseGateInput`] evaluated by `just bench baseline-0`,
/// forwarding the merged Layer 3 [`ClaimsManifest`] when comparative rival arms
/// were executed so live runs never fail closed on `missing_claims_manifest`.
#[must_use]
pub fn build_baseline_0_release_gate_input(
    candidate_version: &str,
    required_families: BTreeMap<String, Vec<String>>,
    candidate_trials: Vec<Layer3TrialRecord>,
    claims_manifest: Option<ClaimsManifest>,
    rate_card: ComputeRateCard,
    calibration: CalibrationConfig,
) -> ReleaseGateInput {
    ReleaseGateInput {
        candidate_version: candidate_version.to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families,
        candidate_trials,
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec!["baseline-0-initial-reference".to_owned()],
        claims_manifest,
        claims_manifest_path: None,
        rate_card,
        rope_delta: calibration.rope_delta,
        declared_views_valid: Some(true),
        calibration: Some(calibration),
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: None,
    }
}

/// Executes Baseline 0 Layer 3 comparative runs across every planned network
/// profile by dispatching split Foxhound and Collie [`CompareRequest`]s under
/// their respective verified shipped binaries (`#4179`), returning the merged
/// trial records and unified [`ClaimsManifest`].
///
/// # Errors
///
/// Returns [`MicroError`] on shipped-binary verification failure, host gate
/// breach, or Proving ground / NDJSON I/O failure.
pub fn execute_baseline_0_layer3_profiles_with_backend(
    req: &Baseline0Request,
    backend: &dyn HostBackend,
    plan: &Baseline0CampaignPlan,
) -> Result<(Vec<Layer3TrialRecord>, Option<ClaimsManifest>), MicroError> {
    let workspace_root = req
        .workspace_root
        .clone()
        .unwrap_or_else(default_workspace_root);
    let commit = req
        .commit
        .clone()
        .unwrap_or_else(|| resolve_git_head_sha(&workspace_root));
    let publishable = !req.allow_dev_slot;
    verify_baseline_0_shipped_binaries(req, &commit, publishable)?;
    let _host_lock = acquire_host_lock(req.lock_path.as_deref(), "baseline-0-layer3")?;
    execute_live_layer3_profiles(req, backend, plan, true)
}

mod frozen_layer3 {
    //! Read each predeclared Layer 3 plan and combine the verified splits.

    use super::{ClaimsManifest, MicroError, Path};

    /// The runner freezes each split before its first warm-up. Never recreate
    /// missing keys from completed trials, even for an all-descriptive split.
    #[expect(
        clippy::disallowed_methods,
        reason = "reads the pre-run Layer 3 sidecar alongside its temporary ledger"
    )]
    pub(super) fn read_split(
        ledger: &Path,
        reported: Option<&ClaimsManifest>,
        comparative: bool,
    ) -> Result<ClaimsManifest, MicroError> {
        let path = ledger.with_extension("claims.json");
        let bytes = std::fs::read(&path).map_err(|source| MicroError::Io {
            context: format!("reading frozen Layer 3 plan `{}`", path.display()),
            source,
        })?;
        let plan: ClaimsManifest =
            serde_json::from_slice(&bytes).map_err(|source| MicroError::Json {
                context: format!("parsing frozen Layer 3 plan `{}`", path.display()),
                source,
            })?;
        if reported != comparative.then_some(&plan)
            || comparative == plan.claims.is_empty()
            || comparative == plan.planned_blocks.is_empty()
            || !plan.claims.is_sorted_by(|a, b| a < b)
            || !plan.planned_blocks.is_sorted_by(|a, b| a < b)
        {
            return Err(MicroError::InvalidArgument(format!(
                "frozen Layer 3 plan `{}` is incomplete, noncanonical or differs from its report",
                path.display()
            )));
        }
        Ok(plan)
    }

    /// Merges per-network-profile Layer 3 [`ClaimsManifest`]s produced by live
    /// `baseline-0` into one unified manifest preserving every predeclared claim
    /// and planned-block join key without duplicates (`#4749`).
    #[must_use]
    pub fn merge_baseline_0_claims_manifests(
        manifests: impl IntoIterator<Item = ClaimsManifest>,
    ) -> Option<ClaimsManifest> {
        let mut claims = std::collections::BTreeSet::new();
        let mut planned_blocks = std::collections::BTreeSet::new();
        for manifest in manifests {
            claims.extend(manifest.claims);
            planned_blocks.extend(manifest.planned_blocks);
        }
        (!claims.is_empty() || !planned_blocks.is_empty()).then(|| ClaimsManifest {
            claims: claims.into_iter().collect(),
            planned_blocks: planned_blocks.into_iter().collect(),
        })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads per-profile Layer 3 NDJSON ledgers from a dedicated TempDir synchronously"
)]
fn execute_live_layer3_profiles(
    req: &Baseline0Request,
    backend: &dyn HostBackend,
    plan: &Baseline0CampaignPlan,
    lock_already_held: bool,
) -> Result<(Vec<Layer3TrialRecord>, Option<ClaimsManifest>), MicroError> {
    let temp_dir = tempfile::tempdir().map_err(|source| MicroError::Io {
        context: "creating temporary directory for Baseline 0 Layer 3 NDJSON ledgers".to_owned(),
        source,
    })?;
    let mut all_trials = Vec::new();
    let mut profile_manifests = Vec::new();
    for (index, &profile) in plan.layer3_network_profiles.iter().enumerate() {
        if plan.layer3_network_profiles[..index].contains(&profile) {
            return Err(MicroError::InvalidArgument(format!(
                "duplicate Baseline 0 network profile `{}`",
                profile.proving_ground_arg()
            )));
        }
        let split = build_baseline_0_layer3_compare_requests(req, plan, profile, temp_dir.path());
        for cmp_req in [split.foxhound, split.collie] {
            if cmp_req.scenarios.is_empty() {
                continue;
            }
            let tmp_ndjson = cmp_req.ndjson_out.clone().ok_or_else(|| {
                MicroError::InvalidArgument(
                    "Baseline 0 Layer 3 CompareRequest missing ndjson_out path".to_owned(),
                )
            })?;
            let report =
                run_competitive_campaign_with_backend_locked(&cmp_req, backend, lock_already_held)?;
            let raw = std::fs::read_to_string(&tmp_ndjson).map_err(|source| MicroError::Io {
                context: format!(
                    "reading Layer 3 NDJSON ledger `{}` for profile `{}`",
                    tmp_ndjson.display(),
                    profile.proving_ground_arg()
                ),
                source,
            })?;
            let mut parsed = parse_ndjson(&raw).map_err(|err| {
                MicroError::InvalidArgument(format!(
                    "parsing Layer 3 NDJSON ledger `{}`: {err}",
                    tmp_ndjson.display()
                ))
            })?;
            let comparative = parsed.iter().any(|r| r.is_active() && !r.is_descriptive());
            profile_manifests.push(frozen_layer3::read_split(
                &tmp_ndjson,
                report.claims_manifest.as_ref(),
                comparative,
            )?);
            all_trials.append(&mut parsed);
        }
    }

    Ok((
        all_trials,
        merge_baseline_0_claims_manifests(profile_manifests),
    ))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "synthetic peak memory bytes fit cleanly in f64"
)]
#[expect(
    clippy::too_many_lines,
    reason = "synthesizes complete Layer3TrialRecord baseline fixture across axes and concurrency blocks"
)]
fn synthesize_baseline_0_layer3_trials(
    commit: &str,
    host: &HostIdentity,
    plan: &Baseline0CampaignPlan,
) -> Result<Vec<Layer3TrialRecord>, MicroError> {
    let mut records = Vec::new();
    let specs = [
        (
            "foxhound",
            "raw",
            0.12_f64,
            0.08_f64,
            0.02_f64,
            64_000_000_u64,
        ),
        (
            "collie",
            "browser",
            0.45_f64,
            0.22_f64,
            0.06_f64,
            220_000_000_u64,
        ),
    ];
    let warmup_iterations = match plan.layer3_lifecycle {
        LifecycleKind::Cold => 0,
        LifecycleKind::Warm => crate::compare::DEFAULT_COMPARE_WARMUP_ITERATIONS,
    };
    for &(product, family, base_wall, base_cpu, base_sys, peak_mem) in &specs {
        let (url, pages, respect_robots, render_js, extract_main_content) =
            crate::validate::smoke_spec_defaults(family, 80, LAYER3_REQUESTED_PAGES, 0);
        let concurrency =
            crate::validate::scenario_concurrency(family, LAYER3_REQUESTED_CONCURRENCY, None);
        // Simulate completed preparation without claiming any adapter or host observations.
        let workload = TrialWorkload {
            inputs: JobInputs {
                requested_pages: LAYER3_REQUESTED_PAGES,
                requested_concurrency: LAYER3_REQUESTED_CONCURRENCY,
                seed: DEFAULT_COMPARE_SEED,
                warmup_iterations,
                target: crate::witness::raw_visit::NormalizedIdentity::parse_url(&url)
                    .map_err(MicroError::InvalidArgument)?
                    .display_key(),
                timeout_ms: LAYER3_TIMEOUT_MS,
                respect_robots,
                render_js,
                extract_main_content,
                controls: BTreeMap::new(),
            },
            verified_warmups: warmup_iterations,
            launch_unix_micros: None,
            service_options: BTreeMap::new(),
            http_client: None,
            traffic: None,
            adapter_reported_success: None,
            adapter_reported_browser_launch: None,
        };
        for &profile in &plan.layer3_network_profiles {
            let workload_digest = workload.inputs.comparison_digest(
                family,
                pages,
                concurrency,
                profile,
                plan.layer3_lifecycle,
                GuaranteeAxis::Matched,
            );
            let rtt_extra = f64::from(profile.rtt_ms()) / 1000.0;
            for block in 0..plan.layer3_blocks {
                let jitter = (f64::from(block) - 2.0) * 0.002;
                let wall = (base_wall + rtt_extra + jitter).max(0.01);
                let wall_ms = wall * 1000.0;
                records.push(Layer3TrialRecord {
                    schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
                    key: PairingKey {
                        campaign: format!("baseline-0-{}", profile.proving_ground_arg()),
                        product_version: env!("CARGO_PKG_VERSION").to_owned(),
                        commit: commit.to_owned(),
                        run_id: "baseline-0-dry-run".to_owned(),
                        host_id: host.host_hard_hash.clone(),
                        workload_digest: workload_digest.clone(),
                        workload_size: Some(pages),
                        allocator: Some("mimalloc".to_owned()),
                        settings_profile: Some(GuaranteeAxis::Matched.label().to_owned()),
                        compile_axis: CompileAxis::Base,
                        guarantee_axis: GuaranteeAxis::Matched,
                        concurrency,
                        block,
                        task: "primary".to_owned(),
                        arm: product.to_owned(),
                        attempt_id: format!(
                            "{product}-{family}-{}-b{block}",
                            profile.proving_ground_arg()
                        ),
                    },
                    family: family.to_owned(),
                    product: product.to_owned(),
                    lifecycle: plan.layer3_lifecycle,
                    network_profile: profile,
                    window_ms: wall_ms,
                    wall_ms,
                    verified_results: pages,
                    false_success_count: 0,
                    same_work_ok: true,
                    oracle_ok: true,
                    timed_out: false,
                    failed_reason: None,
                    usage: ProcessTreeUsage {
                        wall_seconds: wall,
                        cpu: Metric::Measured(CpuUsage {
                            user_seconds: base_cpu,
                            system_seconds: base_sys,
                        }),
                        peak_memory_bytes: Metric::Measured(peak_mem),
                        ram_gb_seconds: Metric::Measured(
                            (peak_mem as f64 / 1_073_741_824.0) * wall,
                        ),
                        memory_samples: 5,
                        memory_sample: MemorySample {
                            sum_pss_bytes: Metric::Measured(peak_mem),
                            sum_uss_bytes: Metric::Measured(peak_mem),
                            rss_anon_bytes: Metric::Measured(peak_mem),
                            ..MemorySample::not_applicable()
                        },
                        processes_observed: 1,
                    },
                    client_usage: None,
                    external_service_charge_usd: None,
                    surviving_children: 0,
                    open_loop: None,
                    latency_histogram: None,
                    invalidation: InvalidationState::Valid,
                    archived: false,
                    archived_at_utc: None,
                    redo_generation: 0,
                    redo_seed: None,
                    redo_reason: None,
                    extraction_f1: None,
                    extraction_rouge_lsum: None,
                    collie_actions: None,
                    delivery_timing: None,
                    witness_eligibility: crate::types::WitnessEligibility::Eligible,
                    rendered_lifetime: None,
                    action_witness: None,
                    provenance: Some(TrialProvenance {
                        execution_class: Some(host.execution_class),
                        workload: Some(workload.clone()),
                        binary_target_triple: Some(SHIPPED_LINUX_MUSL_TARGET.to_owned()),
                        binary_path: Some(format!("/opt/goodfetch/dry-run/{product}-base")),
                        binary_sha256: Some(format!("sha256:dry-run-{product}-base")),
                        requested_executable_cache: Some(PageCacheMode::Unchanged),
                        executable_cache_evidence: ExecutableCacheEvidence::NotRequired,
                        version_track: Some(ComparisonVersionTrack::Functional),
                        ..TrialProvenance::default()
                    }),
                    antibot_w8: None,
                });
            }
        }
    }
    Ok(records)
}

fn baseline_cell_key(view: &CellThreePlusOneViews) -> String {
    let allocator = view
        .allocator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let settings_profile = view
        .settings_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let workload_size = view
        .workload_size
        .map_or_else(|| "n-any".to_owned(), |n| format!("n{n}"));
    format!(
        "baseline0.{}.{}.{}.{}.{}.c{}.{}.{}.{}.{}.{}.{}.{}.{}",
        view.campaign,
        view.host_hard_hash,
        view.compile_axis.label(),
        view.guarantee_axis.label(),
        view.lifecycle.label(),
        view.concurrency,
        view.network_profile.proving_ground_arg(),
        view.product,
        view.family,
        view.arm,
        allocator,
        settings_profile,
        workload_size,
        view.workload_digest,
    )
}

/// Extracts E-Divisive checkpoint metrics keyed by every experimental coordinate
/// `(campaign, host_hard_hash, compile_axis, guarantee_axis, lifecycle,
/// concurrency, network_profile, product, family, arm, allocator,
/// settings_profile, workload_size, workload_digest)` so RTT profiles, hosts, axes, lifecycles,
/// allocators, and concurrencies never overwrite one another (`#4448`, `#4749`).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if a view has an empty `host_hard_hash`,
/// lacks a verified rate, or maps to a duplicate checkpoint metric key (invariant error instead
/// of silent overwrite).
pub fn extract_checkpoint_metrics(
    views: &[CellThreePlusOneViews],
) -> Result<BTreeMap<String, f64>, MicroError> {
    let mut metrics = BTreeMap::new();
    for view in views.iter().filter(|v| !v.is_descriptive()) {
        if view.host_hard_hash.trim().is_empty() {
            return Err(MicroError::InvalidArgument(format!(
                "cannot extract checkpoint metric for `{}/{}/{}` with empty host_hard_hash",
                view.campaign, view.family, view.arm
            )));
        }
        let key = format!("{}.verified_per_sec", baseline_cell_key(view));
        match metrics.entry(key) {
            Entry::Occupied(existing) => {
                return Err(MicroError::InvalidArgument(format!(
                    "duplicate checkpoint metric key `{}` (refusing to overwrite existing value {})",
                    existing.key(),
                    existing.get()
                )));
            }
            Entry::Vacant(slot) => {
                let rate = view.view1_raw.throughput_verified_per_sec.ok_or_else(|| {
                    MicroError::InvalidArgument(format!(
                        "cannot extract checkpoint without a measured rate for `{}`",
                        slot.key()
                    ))
                })?;
                slot.insert(rate);
            }
        }
    }
    Ok(metrics)
}

fn render_baseline_0_markdown(
    commit: &str,
    host: &HostIdentity,
    plan: &Baseline0CampaignPlan,
    calibration: &CalibrationConfig,
    self_check: &Baseline0SelfCheck,
    release_gate: &ReleaseGateDecision,
    smoke_cmd: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Goodfetch Baseline 0 Report (Private Archive)\n");
    let _ = writeln!(out, "- **Commit:** `{commit}`");
    let _ = writeln!(
        out,
        "- **Calibrated Parameters:** `B = {}`, `rope_delta = {:.3}`, `alpha = {:.3}` (`source = {}`)",
        calibration.blocks, calibration.rope_delta, calibration.alpha, calibration.source
    );
    let _ = writeln!(
        out,
        "- **Layer 1:** {} families (`{}` scheduled bricks, `{}` opt-in scale bricks excluded, `--mode {}`)",
        plan.layer1_families.len(),
        plan.layer1_brick_count,
        plan.layer1_opt_in_scale_brick_count,
        plan.layer1_mode.label()
    );
    let _ = writeln!(
        out,
        "- **Layer 2:** {} Foxhound features + {} Collie controls ({}), {} extraction templates, {} open-loop targets",
        plan.layer2_foxhound_features,
        plan.layer2_collie_controls,
        plan.layer2_collie_pages.join(" & "),
        plan.layer2_extraction_templates,
        plan.layer2_open_loop_targets.len()
    );
    let _ = writeln!(
        out,
        "- **Layer 3** `--tier core --lifecycle {} --blocks {}` with {}, {} axis cells and RTT profiles {} (shaper `{}`)",
        plan.layer3_lifecycle.label(),
        plan.layer3_blocks,
        plan.layer3_scenarios.join(", "),
        plan.layer3_axes.len(),
        plan.layer3_network_profiles
            .iter()
            .map(|p| p.proving_ground_arg())
            .collect::<Vec<_>>()
            .join(", "),
        plan.network_shaper.label()
    );
    let _ = writeln!(
        out,
        "- **Self-Checks:** passed={}, zero_invalidated_host={}, same_work=100%({}), oracle=100%({})",
        self_check.passed,
        self_check.zero_invalidated_host_blocks,
        self_check.all_same_work_ok,
        self_check.all_oracle_ok
    );
    let _ = writeln!(
        out,
        "- **Release Gate:** `{:?}` (baseline_established={})\n",
        release_gate.decision,
        release_gate.baseline_established.is_some()
    );
    let mut descriptive = release_gate
        .views
        .iter()
        .filter(|v| v.is_descriptive())
        .peekable();
    if descriptive.peek().is_some() {
        out.push_str("## Descriptive cells outside the comparison\n\n");
        for view in descriptive {
            let _ = writeln!(out, "- `{}`", baseline_cell_key(view));
        }
        out.push('\n');
    }
    let _ = writeln!(out, "## Host Identity\n");
    out.push_str(&host.render_markdown());
    let _ = writeln!(out, "\n## Reproduction Command\n");
    let _ = writeln!(out, "```bash\n{smoke_cmd}\n```");
    out
}

#[expect(
    clippy::disallowed_methods,
    reason = "writes rendered Markdown and NDJSON artifacts synchronously from baseline-0"
)]
fn write_text_file(path: &Path, content: &str, label: &str) -> Result<(), MicroError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
            context: format!("creating {label} directory `{}`", parent.display()),
            source,
        })?;
    }
    std::fs::write(path, content).map_err(|source| MicroError::Io {
        context: format!("writing {label} to `{}`", path.display()),
        source,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "queries host rustc/uname metadata synchronously for E-Divisive HostFingerprint parity"
)]
fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Pure-Rust FIPS 180-4 SHA-256 digest used to compute the 16-hex
/// `goodfetch-ci:<hex>` digest of `ci/image/Containerfile` without adding new
/// crate dependencies to `goodfetch-bench`.
#[expect(
    clippy::many_single_char_names,
    clippy::too_many_lines,
    reason = "FIPS 180-4 SHA-256 round constants and working variables follow standard specification names a..h"
)]
fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
#[cfg_attr(
    unix,
    expect(
        clippy::disallowed_methods,
        reason = "unit tests create temporary executable stubs in a TempDir to exercise shipped-binary verification"
    )
)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::compare::ShippedBinaryBuildInfo;

    fn profile_plan(profile: &str) -> ClaimsManifest {
        serde_json::from_value(serde_json::json!({
            "claims": [{
                "candidate_arm": "foxhound", "rival_arm": "spider", "family": "raw",
                "compile_axis": CompileAxis::Peak, "guarantee_axis": GuaranteeAxis::Matched,
                "concurrency": 4, "primary_metric": "throughput_verified_per_sec",
                "workload_digest": profile, "rival_allocator": "jemalloc",
            }],
            "planned_blocks": [{
                "experiment": profile, "family": "raw", "host_hard_hash": "host",
                "lifecycle": LifecycleKind::Cold, "workload_digest": profile,
                "compile_axis": CompileAxis::Peak, "guarantee_axis": GuaranteeAxis::Matched,
                "concurrency": 4, "block": 7, "task_id": "reserved",
            }],
        }))
        .expect("predeclared Layer 3 plan")
    }

    #[test]
    fn baseline_0_merge_preserves_all_predeclared_keys_in_canonical_order() {
        let a = profile_plan("rtt-0");
        let b = profile_plan("rtt-20");
        let merged =
            merge_baseline_0_claims_manifests([b.clone(), a.clone()]).expect("merged campaign");
        assert_eq!(merged.claims, [a.claims[0].clone(), b.claims[0].clone()]);
        assert_eq!(
            merged.planned_blocks,
            [a.planned_blocks[0].clone(), b.planned_blocks[0].clone()]
        );
        assert!(merge_baseline_0_claims_manifests([ClaimsManifest::default()]).is_none());
    }

    fn read_split_plan(
        frozen: &ClaimsManifest,
        reported: Option<&ClaimsManifest>,
        comparative: bool,
    ) -> Result<ClaimsManifest, MicroError> {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("layer3-foxhound-rtt-20.ndjson");
        let sidecar = dir.path().join("layer3-foxhound-rtt-20.claims.json");
        write_pretty_json(Some(&sidecar), frozen, "pre-run plan").expect("write sidecar");
        frozen_layer3::read_split(&ledger, reported, comparative)
    }

    #[test]
    fn baseline_0_rejects_a_missing_frozen_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("layer3-foxhound-rtt-20.ndjson");
        let plan = profile_plan("rtt-20");
        assert!(matches!(
            frozen_layer3::read_split(&ledger, Some(&plan), true),
            Err(MicroError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[rstest::rstest]
    #[case::comparative(profile_plan("rtt-20"), Some(profile_plan("rtt-20")), true)]
    #[case::descriptive(ClaimsManifest::default(), None, false)]
    fn baseline_0_requires_an_identical_frozen_sidecar_for_each_split(
        #[case] frozen: ClaimsManifest,
        #[case] reported: Option<ClaimsManifest>,
        #[case] comparative: bool,
    ) {
        assert_eq!(
            read_split_plan(&frozen, reported.as_ref(), comparative).expect("matching split"),
            frozen
        );
    }

    #[rstest::rstest]
    #[case::missing_report(profile_plan("rtt-20"), None, true)]
    #[case::unexpected_report(profile_plan("rtt-20"), Some(profile_plan("rtt-20")), false)]
    #[case::empty_comparative_split(ClaimsManifest::default(), None, true)]
    fn baseline_0_rejects_the_wrong_kind_of_frozen_plan(
        #[case] frozen: ClaimsManifest,
        #[case] reported: Option<ClaimsManifest>,
        #[case] comparative: bool,
    ) {
        assert!(matches!(
            read_split_plan(&frozen, reported.as_ref(), comparative),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[test]
    fn baseline_0_rejects_a_changed_planned_block() {
        let frozen = profile_plan("rtt-20");
        let mut reported = frozen.clone();
        reported.planned_blocks[0].block = 8;
        assert!(matches!(
            read_split_plan(&frozen, Some(&reported), true),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[rstest::rstest]
    #[case::duplicate_block(|p: &mut ClaimsManifest| p.planned_blocks.push(p.planned_blocks[0].clone()))]
    #[case::omitted_blocks(|p: &mut ClaimsManifest| p.planned_blocks.clear())]
    #[case::orphan_block(|p: &mut ClaimsManifest| p.claims.clear())]
    fn baseline_0_rejects_a_malformed_plan_even_when_its_report_matches(
        #[case] change: fn(&mut ClaimsManifest),
    ) {
        let mut plan = profile_plan("rtt-20");
        change(&mut plan);
        assert!(matches!(
            read_split_plan(&plan, Some(&plan), true),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[cfg(unix)]
    const STUB_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    #[cfg(unix)]
    fn write_musl_stub(dir: &Path, product: Product, axis: CompileAxis) -> PathBuf {
        let peak = axis == CompileAxis::Peak;
        let info = ShippedBinaryBuildInfo {
            allocator: "mimalloc".to_owned(),
            profile: "release".to_owned(),
            pgo_corpus_sha256: peak.then(|| {
                crate::pgo::load_and_verify_pgo_manifest(&crate::pgo::default_committed_pgo_dir())
                    .expect("committed held-out profile")
                    .profdata_sha256
            }),
            symbol_ordering: peak,
            target_triple: SHIPPED_LINUX_MUSL_TARGET.to_owned(),
            commit_sha: STUB_HEAD.to_owned(),
            tree_dirty: false,
        };
        let payload = serde_json::to_string(&info).expect("serialize ShippedBinaryBuildInfo");
        let name = product.executable_name();
        let path = dir.join(format!("{name}-{}", axis.label()));
        let script = format!(
            "#!/bin/sh\n: > \"$0.probed\"\ncase \"$1\" in\n  --version) echo '{name} {}' ;;\n  --build-info-json) printf '%s\\n' '{}' ;;\n  *) exit 1 ;;\nesac\n",
            env!("CARGO_PKG_VERSION"),
            payload.replace('\'', "'\\''")
        );
        write_executable(&path, &script);
        path
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, script: &str) {
        // Avoid inheriting a writable fd to the executable across parallel test forks.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 0755 "$1""#, "--"])
            .arg(path)
            .arg(script)
            .status()
            .expect("write musl stub");
        assert!(status.success());
    }

    #[test]
    fn baseline_0_defaults_to_comparable_cold_browsers() {
        assert_eq!(Baseline0Request::default().lifecycle, LifecycleKind::Cold);
    }

    #[rstest::rstest]
    #[case::collie_cold(Product::Collie, LifecycleKind::Cold, "--lifecycle cold ")]
    #[case::collie_warm(Product::Collie, LifecycleKind::Warm, "--lifecycle warm ")]
    #[case::foxhound_cold(Product::Foxhound, LifecycleKind::Cold, "--lifecycle cold ")]
    #[case::foxhound_warm(Product::Foxhound, LifecycleKind::Warm, "--lifecycle warm ")]
    fn baseline_0_preserves_browser_lifecycle(
        #[case] product: Product,
        #[case] lifecycle: LifecycleKind,
        #[case] flag: &str,
    ) {
        let request = Baseline0Request {
            lifecycle,
            ..Baseline0Request::default()
        };
        let plan = plan_baseline_0_campaign(&load_builtin_calibration(), &request);
        let split = build_baseline_0_layer3_compare_requests(
            &request,
            &plan,
            NetworkLatencyProfile::Rtt0,
            Path::new("."),
        );
        let comparison = match product {
            Product::Collie => split.collie,
            Product::Foxhound => split.foxhound,
        };
        assert_eq!(comparison.lifecycle, lifecycle);
        assert!(comparison.reproduction_command.contains(flag));
    }

    #[test]
    fn split_layer3_compare_requests_partition_scenarios_and_exclude_sibling_product() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cal = load_builtin_calibration();
        let req = Baseline0Request {
            foxhound_base_bin: Some(PathBuf::from("/opt/goodfetch/foxhound-base")),
            foxhound_peak_bin: Some(PathBuf::from("/opt/goodfetch/foxhound-peak")),
            collie_base_bin: Some(PathBuf::from("/opt/goodfetch/collie-base")),
            collie_peak_bin: Some(PathBuf::from("/opt/goodfetch/collie-peak")),
            lifecycle: LifecycleKind::Cold,
            ..Baseline0Request::default()
        };
        let plan = plan_baseline_0_campaign(&cal, &req);
        let split = build_baseline_0_layer3_compare_requests(
            &req,
            &plan,
            NetworkLatencyProfile::Rtt20,
            dir.path(),
        );

        assert_eq!(split.foxhound.tier, CampaignTier::Core);
        assert_eq!(split.foxhound.competitors, Vec::<String>::new());
        assert_eq!(
            split.foxhound.exclude_competitors,
            vec!["collie".to_owned()]
        );
        assert_eq!(
            split.foxhound.scenarios,
            vec![
                "raw".to_owned(),
                "polite".to_owned(),
                "extraction".to_owned()
            ]
        );
        assert_eq!(split.foxhound.base_bin, req.foxhound_base_bin);
        assert_eq!(split.foxhound.peak_bin, req.foxhound_peak_bin);

        assert_eq!(split.collie.tier, CampaignTier::Core);
        assert_eq!(split.collie.competitors, Vec::<String>::new());
        assert_eq!(
            split.collie.exclude_competitors,
            vec!["foxhound".to_owned()]
        );
        assert_eq!(split.collie.scenarios, vec!["browser".to_owned()]);
        assert_eq!(split.collie.base_bin, req.collie_base_bin);
        assert_eq!(split.collie.peak_bin, req.collie_peak_bin);

        assert_ne!(
            split.foxhound.ndjson_out, split.collie.ndjson_out,
            "Foxhound and Collie Layer 3 NDJSON ledgers must write to distinct files"
        );
    }

    #[cfg(unix)]
    fn split_binaries(dir: &Path) -> Baseline0Request {
        Baseline0Request {
            foxhound_base_bin: Some(write_musl_stub(dir, Product::Foxhound, CompileAxis::Base)),
            foxhound_peak_bin: Some(write_musl_stub(dir, Product::Foxhound, CompileAxis::Peak)),
            collie_base_bin: Some(write_musl_stub(dir, Product::Collie, CompileAxis::Base)),
            collie_peak_bin: Some(write_musl_stub(dir, Product::Collie, CompileAxis::Peak)),
            ..Baseline0Request::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn verify_baseline_0_shipped_binaries_requires_four_distinct_musl_binaries_when_publishable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let req = split_binaries(dir.path());
        let verified = verify_baseline_0_shipped_binaries(&req, STUB_HEAD, true)
            .expect("four distinct valid musl binaries must pass publishable check");
        assert_eq!(
            verified.foxhound.base.expect("base").product,
            Product::Foxhound
        );
        assert_eq!(
            verified.foxhound.peak.expect("peak").product,
            Product::Foxhound
        );
        assert_eq!(verified.collie.base.expect("base").product, Product::Collie);
        assert_eq!(verified.collie.peak.expect("peak").product, Product::Collie);
    }

    #[cfg(unix)]
    #[test]
    fn baseline_0_rejects_swapped_product_pairs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut req = split_binaries(dir.path());
        std::mem::swap(&mut req.foxhound_base_bin, &mut req.collie_base_bin);
        std::mem::swap(&mut req.foxhound_peak_bin, &mut req.collie_peak_bin);

        assert!(matches!(
            verify_baseline_0_shipped_binaries(&req, STUB_HEAD, true),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn baseline_0_rejects_one_pair_shared_across_products() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut req = split_binaries(dir.path());
        req.collie_base_bin.clone_from(&req.foxhound_base_bin);
        req.collie_peak_bin.clone_from(&req.foxhound_peak_bin);

        assert!(matches!(
            verify_baseline_0_shipped_binaries(&req, STUB_HEAD, true),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn baseline_0_rejects_identical_binary_contents_across_products() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut req = split_binaries(dir.path());
        // Each launcher delegates to its own valid Base. Only the bytes coincide.
        let launcher = "#!/bin/sh\nexec \"$0-base\" \"$@\"\n";
        let foxhound = dir.path().join(Product::Foxhound.executable_name());
        let collie = dir.path().join(Product::Collie.executable_name());
        write_executable(&foxhound, launcher);
        write_executable(&collie, launcher);
        req.foxhound_base_bin = Some(foxhound);
        req.collie_base_bin = Some(collie);
        let verified = verify_baseline_0_shipped_binaries(&req, STUB_HEAD, false)
            .expect("both launchers identify the right Product");
        let foxhound = verified.foxhound.base.expect("Foxhound Base");
        let collie = verified.collie.base.expect("Collie Base");
        assert_ne!(foxhound.path, collie.path);
        assert_eq!(foxhound.sha256, collie.sha256);

        assert!(matches!(
            verify_baseline_0_shipped_binaries(&req, STUB_HEAD, true),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn baseline_0_dev_allows_linked_fallback() {
        let req = Baseline0Request {
            allow_dev_slot: true,
            ..Baseline0Request::default()
        };
        let linked =
            verify_baseline_0_shipped_binaries(&req, STUB_HEAD, false).expect("linked dev");
        assert!(linked.collie.is_empty() && linked.foxhound.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn baseline_0_dev_checks_each_supplied_binary_but_allows_linked_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut req = Baseline0Request {
            allow_dev_slot: true,
            collie_base_bin: Some(write_musl_stub(
                dir.path(),
                Product::Collie,
                CompileAxis::Base,
            )),
            ..Baseline0Request::default()
        };
        let verified = verify_baseline_0_shipped_binaries(&req, STUB_HEAD, false)
            .expect("single matching dev binary");
        assert_eq!(verified.collie.base.expect("base").product, Product::Collie);
        assert!(verified.foxhound.is_empty());
        req.foxhound_base_bin = req.collie_base_bin.take();
        assert!(matches!(
            verify_baseline_0_shipped_binaries(&req, STUB_HEAD, false),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case::foxhound_base(|r: &mut Baseline0Request| r.foxhound_base_bin = None)]
    #[case::foxhound_peak(|r: &mut Baseline0Request| r.foxhound_peak_bin = None)]
    #[case::collie_base(|r: &mut Baseline0Request| r.collie_base_bin = None)]
    #[case::collie_peak(|r: &mut Baseline0Request| r.collie_peak_bin = None)]
    fn verify_baseline_0_shipped_binaries_fails_closed_when_split_flag_missing(
        #[case] clear_flag: fn(&mut Baseline0Request),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut req = split_binaries(dir.path());
        clear_flag(&mut req);

        assert!(matches!(
            verify_baseline_0_shipped_binaries(&req, STUB_HEAD, true),
            Err(MicroError::InvalidArgument(_))
        ));
        assert!(
            std::fs::read_dir(dir.path())
                .expect("stub directory")
                .all(|entry| entry.expect("stub").path().extension().is_none()),
            "missing flags must fail before any executable is probed"
        );
    }
}
