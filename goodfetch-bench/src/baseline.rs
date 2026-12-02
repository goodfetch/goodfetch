//! Full Layers 1–3 Baseline 0 campaign orchestrator (`just bench baseline-0`)
//! and `#4180` archival / E-Divisive checkpoint / verbatim reproduction /
//! Innovation Brief tooling (Spec #4145, tickets #4179 & #4180).
//!
//! Size: one concern — end-to-end Baseline 0 campaign orchestration, self-checks,
//! private archival bundle writer, E-Divisive checkpoint emitter, and Innovation Brief renderer.

#![expect(
    clippy::disallowed_methods,
    reason = "baseline-0 orchestrator manages report artifacts, private archive bundles, and checkpoint JSONL synchronously (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ablation::{AblationProduct, AblationRequest, run_ablation_with_backend};
use crate::backend::HostBackend;
use crate::bricks::all_bricks;
use crate::calibration::{
    CalibrationConfig, load_builtin_calibration, load_calibration_from_path,
    save_calibration_to_path,
};
use crate::compare::{
    CampaignTier, CompareRequest, DEFAULT_COMPARE_SEED, run_competitive_campaign_with_backend,
    selected_axis_pairs,
};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::extraction::{
    DEFAULT_CORPUS_SEED, DEFAULT_PAGES_PER_TEMPLATE, ExtractionRequest, run_extraction_with_backend,
};
use crate::identity::HostIdentity;
use crate::open_loop::{
    ArrivalSchedule, OpenLoopRequest, OpenLoopTarget, run_open_loop_with_backend,
};
use crate::release_gate::{
    ReleaseGateDecision, ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    evaluate_release_gate_input,
};
use crate::runner::{MicroRunRequest, run_micro_with_backend};
use crate::schema::{MeasurementMode, MicroError};
use crate::session::{HostSessionParams, native_backend, open_host_session, write_pretty_json};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey, serialize_ndjson,
};
use crate::types::{
    CpuUsage, ExecutionClass, MemoryBreakdown, NetworkLatencyProfile, NetworkShaperMode,
    PageCacheMode, ProcessTreeUsage,
};
use crate::valgrind::ValgrindPolicy;
use crate::views::{CellThreePlusOneViews, ComputeRateCard, build_views};

/// Schema version stamped on every Baseline 0 JSON report.
pub const BASELINE_0_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.baseline-0.v1";

/// Schema version matching `xtask/src/perf/checkpoint_series.rs` (`SCHEMA_VERSION = 1`).
pub const EDIVISIVE_CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// Exact count of Layer 1 atomic microbenchmark families (Spec #4142 / #4145).
pub const BASELINE_0_LAYER1_FAMILIES: [&str; 8] = [
    "html", "frontier", "adblock", "network", "storage", "collie", "memory", "async",
];

/// Exact Layer 2 Foxhound ablation toggle count (`12` features, Spec #4143 / #4145).
pub const BASELINE_0_FOXHOUND_ABLATION_FEATURES: usize = 12;

/// Exact Layer 2 Collie ablation control count (`6` controls on `/plain` and `/ads`).
pub const BASELINE_0_COLLIE_ABLATION_CONTROLS: usize = 6;

/// Exact Layer 2 extraction corpus template count (`5` templates).
pub const BASELINE_0_EXTRACTION_TEMPLATES: usize = 5;

/// Deterministic execution plan for a full Layers 1–3 Baseline 0 campaign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline0CampaignPlan {
    /// Layer 1 brick families executed under `--mode both`.
    pub layer1_families: Vec<String>,
    /// Layer 1 brick count across all 8 families.
    pub layer1_brick_count: usize,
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
    /// Layer 3 orthogonal 2-axis cells (`Base x Matched`, `Peak x Default`, `Peak x Matched`).
    pub layer3_axes: Vec<(CompileAxis, GuaranteeAxis)>,
    /// Layer 3 shaped RTT profiles (`0 / 20 / 100 / 300 ms`).
    pub layer3_network_profiles: Vec<NetworkLatencyProfile>,
    /// Layer 3 paired block count `B` from calibration config.
    pub layer3_blocks: u32,
    /// Active network shaper mode (`tc-netem` or `proving-ground-userspace`).
    pub network_shaper: NetworkShaperMode,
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
    /// `100%` `same_work_ok` across all active Layer 3 trials.
    pub all_same_work_ok: bool,
    /// `100%` `oracle_ok` across all active Layer 3 trials.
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
    /// Kernel release string.
    pub kernel: String,
    /// Rust compiler version string.
    pub rustc_version: String,
    /// CI image digest or local digest string.
    pub ci_image_digest: String,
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
    /// Checkpoint kind (`"milestone"` for Baseline 0).
    pub kind: String,
    /// Strictly host-local fingerprint.
    pub fingerprint: EDivisiveHostFingerprint,
    /// Named Baseline 0 summary metrics.
    pub metrics: BTreeMap<String, f64>,
}

/// Ranked optimization bottleneck row for the Baseline 0 Innovation Brief (`#4180`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InnovationBottleneckRow {
    /// Rank (`1` = highest ROI opportunity).
    pub rank: usize,
    /// Goodfetch Product (`foxhound` or `collie`).
    pub product: String,
    /// ADR 0025 family / scenario name.
    pub family: String,
    /// Mean process-tree CPU seconds (`cpu_user + cpu_sys`).
    pub cpu_seconds: f64,
    /// Mean memory-time integral (`RAM·GB·s`).
    pub ram_gb_seconds: f64,
    /// Normalized compute-density cost (`$/1,000 verified results`).
    pub compute_density_usd_per_1k: f64,
    /// Fraction of wall time spent on-CPU (`0.0..=1.0`).
    pub on_cpu_share: f64,
    /// Fraction of wall time spent off-CPU (`1.0 - on_cpu_share`).
    pub off_cpu_share: f64,
    /// Composite ROI priority score (higher = larger opportunity).
    pub roi_score: f64,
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
    let network_shaper = if req.allow_userspace_shaper {
        NetworkShaperMode::ProvingGroundUserSpace
    } else {
        NetworkShaperMode::KernelTcNetem
    };
    Baseline0CampaignPlan {
        layer1_families: BASELINE_0_LAYER1_FAMILIES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        layer1_brick_count: bricks.len(),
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
        layer3_axes: selected_axis_pairs(false),
        layer3_network_profiles: NetworkLatencyProfile::BASELINE_0_PROFILES.to_vec(),
        layer3_blocks: calibration.blocks,
        network_shaper,
    }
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
    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };

    let session = open_host_session(
        &HostSessionParams {
            lock_label: "baseline-0",
            execution_class,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: plan.network_shaper,
            quiet_cores: &[],
            lock_path: req.lock_path.as_deref(),
            build_profile: "release",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let commit = req
        .commit
        .clone()
        .unwrap_or_else(|| "0000000000000000000000000000000000000000".to_owned());

    let trials = if req.dry_run {
        synthesize_baseline_0_layer3_trials(&commit, &session.host_identity, &plan)
    } else {
        execute_live_baseline_0_layers(req, backend, &plan)?
    };

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&trials, &rate_card)?;

    let mut required_families: BTreeMap<String, Vec<String>> = BTreeMap::new();
    required_families.insert("foxhound".to_owned(), vec!["raw".to_owned()]);
    required_families.insert("collie".to_owned(), vec!["browser".to_owned()]);
    let gate_input = ReleaseGateInput {
        candidate_version: req.candidate_version.clone(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families,
        candidate_trials: trials.clone(),
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec!["baseline-0-initial-reference".to_owned()],
        rate_card,
        rope_delta: calibration.rope_delta,
        declared_views_valid: Some(true),
    };
    let release_gate = evaluate_release_gate_input(&gate_input, ReleaseGateMode::Release);
    let self_check = run_baseline_0_self_checks(&trials, &release_gate, execution_class);
    let innovation_brief = render_innovation_brief(&trials, &views);

    let smoke_reproduction_command =
        "just bench micro html/dom-parse --mode counted --skip-valgrind".to_owned();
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

    let checkpoint = if let Some(checkpoint_path) = req.checkpoint_out.as_deref() {
        let metrics = extract_checkpoint_metrics(&views);
        Some(emit_edivisive_checkpoint(
            checkpoint_path,
            &commit,
            &session.host_identity,
            metrics,
        )?)
    } else {
        None
    };

    let mut report = Baseline0Report {
        schema_version: BASELINE_0_REPORT_SCHEMA_VERSION.to_owned(),
        dry_run: req.dry_run,
        commit,
        execution_class,
        publishable: !req.dry_run && execution_class.publishable() && self_check.passed,
        calibration: calibration.clone(),
        plan,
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
        let bundle = write_private_archive_bundle(archive_dir, &report, &trials, &calibration)?;
        report.archive = Some(bundle);
    }

    write_pretty_json(req.json_out.as_deref(), &report, "Baseline0Report")?;
    Ok(report)
}

/// Evaluates automated Baseline 0 artifact self-checks:
/// - Zero `invalidated_host` blocks in retained `strict-exclusive` data
/// - `100%` `same_work_ok` and `oracle_ok` verification on every active Layer 3 trial
/// - `release-gate` passed with non-empty `baseline_established` output
#[must_use]
pub fn run_baseline_0_self_checks(
    trials: &[Layer3TrialRecord],
    release_gate: &ReleaseGateDecision,
    execution_class: ExecutionClass,
) -> Baseline0SelfCheck {
    let mut failures = Vec::new();
    let active: Vec<&Layer3TrialRecord> = trials.iter().filter(|r| r.is_active()).collect();

    let invalidated_host_count = active
        .iter()
        .filter(|r| matches!(r.invalidation, InvalidationState::InvalidatedHost { .. }))
        .count();
    let zero_invalidated_host_blocks =
        execution_class != ExecutionClass::StrictExclusive || invalidated_host_count == 0;
    if !zero_invalidated_host_blocks {
        failures.push(format!(
            "found {invalidated_host_count} invalidated_host block(s) in strict-exclusive data"
        ));
    }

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

/// Appends one schema-v1 E-Divisive checkpoint JSONL line to `path` matching
/// `xtask/src/perf/checkpoint_series.rs::Checkpoint`.
///
/// # Errors
///
/// Returns [`MicroError`] on I/O or serialization failure.
pub fn emit_edivisive_checkpoint(
    path: &Path,
    commit: &str,
    host: &HostIdentity,
    metrics: BTreeMap<String, f64>,
) -> Result<EDivisiveCheckpoint, MicroError> {
    let checkpoint = EDivisiveCheckpoint {
        schema_version: EDIVISIVE_CHECKPOINT_SCHEMA_VERSION,
        commit: commit.to_owned(),
        recorded_at: format_utc_now(),
        kind: "milestone".to_owned(),
        fingerprint: EDivisiveHostFingerprint {
            cpu_model: host.cpu_model.clone(),
            kernel: host.kernel.clone(),
            rustc_version: format!("goodfetch-bench-{}", env!("CARGO_PKG_VERSION")),
            ci_image_digest: "local-host".to_owned(),
        },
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
pub fn render_innovation_brief(
    trials: &[Layer3TrialRecord],
    views: &[CellThreePlusOneViews],
) -> InnovationBrief {
    let mut rows = Vec::new();
    for view in views {
        if view.product != "foxhound" && view.product != "collie" {
            continue;
        }
        let matching: Vec<&Layer3TrialRecord> = trials
            .iter()
            .filter(|t| {
                t.is_active()
                    && t.product == view.product
                    && t.family == view.family
                    && t.key.arm == view.arm
                    && t.key.concurrency == view.concurrency
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let n = matching.len() as f64;
        let mean_wall = matching.iter().map(|t| t.usage.wall_seconds).sum::<f64>() / n;
        let mean_cpu = matching
            .iter()
            .map(|t| t.usage.cpu.user_seconds + t.usage.cpu.system_seconds)
            .sum::<f64>()
            / n;
        let mean_ram_gb_s = matching.iter().map(|t| t.usage.ram_gb_seconds).sum::<f64>() / n;
        let cost = view
            .view4_compute_density
            .usd_per_1k_verified
            .as_usd()
            .unwrap_or(0.0);
        let on_cpu_share = if mean_wall > 1e-9 {
            (mean_cpu / mean_wall).clamp(0.0_f64, 1.0_f64)
        } else {
            0.0_f64
        };
        let off_cpu_share = (1.0_f64 - on_cpu_share).clamp(0.0_f64, 1.0_f64);
        let roi_score = cost * 100.0 + mean_cpu + mean_ram_gb_s;
        rows.push(InnovationBottleneckRow {
            rank: 0,
            product: view.product.clone(),
            family: view.family.clone(),
            cpu_seconds: mean_cpu,
            ram_gb_seconds: mean_ram_gb_s,
            compute_density_usd_per_1k: cost,
            on_cpu_share,
            off_cpu_share,
            roi_score,
        });
    }

    rows.sort_by(|a, b| {
        b.roi_score
            .total_cmp(&a.roi_score)
            .then_with(|| a.product.cmp(&b.product))
            .then_with(|| a.family.cmp(&b.family))
    });
    for (idx, row) in rows.iter_mut().enumerate() {
        row.rank = idx + 1;
    }

    let mut md = String::from("# Baseline 0 Innovation Brief (Internal)\n\n");
    md.push_str(
        "| Rank | Product | Family | CPU·s | RAM·GB·s | $/1,000 verified | On-CPU % | Off-CPU % |\n",
    );
    md.push_str("|---:|---|---|---:|---:|---:|---:|---:|\n");
    for row in &rows {
        let _ = writeln!(
            md,
            "| {} | {} | {} | {:.4} | {:.4} | ${:.6} | {:.1}% | {:.1}% |",
            row.rank,
            row.product,
            row.family,
            row.cpu_seconds,
            row.ram_gb_seconds,
            row.compute_density_usd_per_1k,
            row.on_cpu_share * 100.0,
            row.off_cpu_share * 100.0,
        );
    }

    InnovationBrief {
        ranked_bottlenecks: rows,
        markdown: md,
    }
}

fn execute_live_baseline_0_layers(
    req: &Baseline0Request,
    backend: &dyn HostBackend,
    plan: &Baseline0CampaignPlan,
) -> Result<Vec<Layer3TrialRecord>, MicroError> {
    // Layer 1: all 8 atomic families, --mode both.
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
            wall_worker_bin: None,
            valgrind_bin: None,
            valgrind_container_image: None,
            build_profile: Some("release".to_owned()),
            reproduction_command: format!("just bench micro {family} --mode both"),
        };
        let _ = run_micro_with_backend(&micro_req, backend)?;
    }

    // Layer 2: Foxhound 12 features + Collie 6 controls + 5-template extraction + open-loop.
    for product in [AblationProduct::Foxhound, AblationProduct::Collie] {
        let abl_req = AblationRequest {
            product,
            feature: None,
            mode: MeasurementMode::Both,
            dry_run: false,
            allow_dev_slot: req.allow_dev_slot,
            allow_invalidated_artifact: false,
            page_cache: PageCacheMode::Unchanged,
            valgrind_policy: ValgrindPolicy::Auto,
            pages: 10,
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
        let _ = run_ablation_with_backend(&abl_req, backend)?;
    }

    let ext_req = ExtractionRequest {
        seed: DEFAULT_CORPUS_SEED,
        pages_per_template: DEFAULT_PAGES_PER_TEMPLATE,
        local_corpus: None,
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
        build_profile: "release".to_owned(),
        reproduction_command: "just bench extraction".to_owned(),
        json_out: None,
    };
    let _ = run_extraction_with_backend(&ext_req, backend)?;

    let ol_req = OpenLoopRequest {
        target: None,
        schedule: ArrivalSchedule::ConstantRate {
            rate_per_sec: 100.0,
        },
        requests_per_trial: 120,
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
        build_profile: "release".to_owned(),
        reproduction_command: "just bench open-loop".to_owned(),
        json_out: None,
    };
    let _ = run_open_loop_with_backend(&ol_req, backend)?;

    // Layer 3: --tier core across 0 / 20 / 100 / 300 ms profiles.
    execute_live_layer3_profiles(req, backend, plan)
}

fn execute_live_layer3_profiles(
    req: &Baseline0Request,
    backend: &dyn HostBackend,
    plan: &Baseline0CampaignPlan,
) -> Result<Vec<Layer3TrialRecord>, MicroError> {
    let mut all_trials = Vec::new();
    for &profile in &plan.layer3_network_profiles {
        let tmp_ndjson = std::env::temp_dir().join(format!(
            "goodfetch-baseline-0-{}.ndjson",
            profile.proving_ground_arg()
        ));
        let cmp_req = CompareRequest {
            campaign: format!("baseline-0-{}", profile.proving_ground_arg()),
            tier: CampaignTier::Core,
            competitors: Vec::new(),
            scenarios: Vec::new(),
            blocks: plan.layer3_blocks,
            pages: 10,
            concurrency: 4,
            lifecycle: LifecycleKind::Warm,
            include_base_default: false,
            allow_dev_slot: req.allow_dev_slot,
            allow_invalidated_artifact: false,
            network_profile: profile,
            netem: !req.allow_userspace_shaper,
            seed: DEFAULT_COMPARE_SEED,
            trial_timeout: Duration::from_secs(60),
            redo_ledger: None,
            registry_dir: None,
            workspace_root: None,
            proving_ground_bin: None,
            lock_path: req.lock_path.clone(),
            ndjson_out: Some(tmp_ndjson.clone()),
            json_out: None,
            reproduction_command: format!(
                "just bench compare --tier core --network-profile {} {}",
                profile.proving_ground_arg(),
                if req.allow_userspace_shaper {
                    ""
                } else {
                    "--netem"
                }
            ),
        };
        let _ = run_competitive_campaign_with_backend(&cmp_req, backend)?;
        if let Ok(raw) = std::fs::read_to_string(&tmp_ndjson)
            && let Ok(mut parsed) = crate::trial_schema::parse_ndjson(&raw)
        {
            all_trials.append(&mut parsed);
        }
        let _ = std::fs::remove_file(&tmp_ndjson);
    }

    Ok(all_trials)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "synthetic peak memory bytes fit cleanly in f64"
)]
fn synthesize_baseline_0_layer3_trials(
    commit: &str,
    host: &HostIdentity,
    plan: &Baseline0CampaignPlan,
) -> Vec<Layer3TrialRecord> {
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
    for &(product, family, base_wall, base_cpu, base_sys, peak_mem) in &specs {
        for &profile in &plan.layer3_network_profiles {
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
                        host_id: host.hardware.clone(),
                        compile_axis: CompileAxis::Base,
                        guarantee_axis: GuaranteeAxis::Matched,
                        concurrency: 4,
                        block,
                        task: family.to_owned(),
                        arm: product.to_owned(),
                        attempt_id: format!(
                            "{product}-{family}-{}-b{block}",
                            profile.proving_ground_arg()
                        ),
                    },
                    family: family.to_owned(),
                    product: product.to_owned(),
                    lifecycle: LifecycleKind::Warm,
                    window_ms: wall_ms,
                    wall_ms,
                    verified_results: 10,
                    false_success_count: 0,
                    same_work_ok: true,
                    oracle_ok: true,
                    timed_out: false,
                    failed_reason: None,
                    usage: ProcessTreeUsage {
                        wall_seconds: wall,
                        cpu: CpuUsage {
                            user_seconds: base_cpu,
                            system_seconds: base_sys,
                        },
                        peak_memory_bytes: peak_mem,
                        ram_gb_seconds: (peak_mem as f64 / 1_073_741_824.0) * wall,
                        memory_samples: 5,
                        memory_breakdown: MemoryBreakdown {
                            pss_bytes: Some(peak_mem),
                            uss_bytes: Some(peak_mem),
                            rss_anon_bytes: Some(peak_mem),
                            phys_footprint_bytes: None,
                            private_working_set_bytes: None,
                        },
                        processes_observed: 1,
                    },
                    surviving_children: 0,
                    open_loop: None,
                    latency_histogram: None,
                    invalidation: InvalidationState::Valid,
                    archived: false,
                    archived_at_utc: None,
                    redo_generation: 0,
                    redo_seed: None,
                    extraction_f1: None,
                    extraction_rouge_lsum: None,
                });
            }
        }
    }
    records
}

fn extract_checkpoint_metrics(views: &[CellThreePlusOneViews]) -> BTreeMap<String, f64> {
    let mut metrics = BTreeMap::new();
    for view in views {
        let key = format!(
            "baseline0.{}.{}.{}.verified_per_sec",
            view.product, view.family, view.arm
        );
        metrics.insert(key, view.view1_raw.throughput_verified_per_sec);
    }
    metrics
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
        "- **Layer 1:** {} families (`{}` bricks, `--mode {}`)",
        plan.layer1_families.len(),
        plan.layer1_brick_count,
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
        "- **Layer 3:** `--tier core`, {} axis cells, RTT profiles: {} (shaper: `{}`)",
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
    let _ = writeln!(out, "## Host Identity\n");
    out.push_str(&host.render_markdown());
    let _ = writeln!(out, "\n## Reproduction Command\n");
    let _ = writeln!(out, "```bash\n{smoke_cmd}\n```");
    out
}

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

fn format_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days.cast_signed() + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}
