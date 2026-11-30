//! Orthogonal 2-axis Layer 3 competitive campaign engine (`Base | Peak` x
//! `Default | Matched`), 2-point marginal Callgrind (`I(N2) - I(N1)`), and
//! unified report output (spec #4144, ticket #4174).
//!
//! Executes interleaved paired blocks inside Spec 1's [`HostBackend`] (zero
//! trial retries, per-attempt Proving ground reset, non-destructive interleaved
//! `--redo`), emits raw NDJSON trials + ADR 0025 3+1 views + paired-block
//! Standings + `targets_summary` for `xtask::targets`.
#![expect(
    clippy::disallowed_methods,
    reason = "competitive campaign runner manages output files and seeds synchronously (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use goodfetch_test_support::ReceivedRequests;
use serde::{Deserialize, Serialize};

use crate::adapter::{
    AdapterTrialExecution, AdapterTrialSpec, WarmAdapterSession, build_competitor, run_cold_trial,
};
use crate::backend::HostBackend;
use crate::competitor::{
    CompetitorTier, CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor,
    default_registry_dir, default_workspace_root, discover_competitors,
};
use crate::identity::HostIdentity;
use crate::pgo::disclose_profile_pgo;
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;
use crate::session::{HostSessionParams, native_backend, open_host_session, write_pretty_json};
use crate::stats::{PairedStatsConfig, StandingComparison, compare_paired_blocks};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    apply_interleaved_redo, parse_ndjson, serialize_ndjson,
};
use crate::types::{ExecutionClass, PageCacheMode, RunTermination};
use crate::validate::build_smoke_spec;
use crate::views::{CellThreePlusOneViews, ComputeRateCard, build_views};

/// Schema version stamped on every Layer 3 unified competitive report.
pub const COMPETITIVE_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.compare.v1";

/// Default Layer 3 Proving ground seed (strictly disjoint from Layer 1 and held-out PGO).
pub const DEFAULT_COMPARE_SEED: u64 = 4144;

/// Campaign tier selector (`core` < 20 min on quiet CCX53, `full` all registered).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CampaignTier {
    /// Core competitive roster (Foxhound, Collie, Spider, Crawlee JS/Py, Scrapy, Playwright, Puppeteer/Stagehand).
    #[default]
    Core,
    /// All registered competitors including optional `--tier full` additions.
    Full,
}

/// 2-point marginal Callgrind instruction slope (`I(N2) - I(N1)`, fix `A8`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarginalCallgrindSlope {
    /// Smaller scale point `N1`.
    pub n1: u64,
    /// Total instructions at `N1`.
    pub ir_n1: u64,
    /// Larger scale point `N2` (`N2 > N1`).
    pub n2: u64,
    /// Total instructions at `N2`.
    pub ir_n2: u64,
    /// Marginal instructions per unit `(I(N2) - I(N1)) / (N2 - N1)`.
    pub marginal_ir_per_unit: f64,
    /// Implied fixed startup overhead `I(N1) - marginal * N1`.
    pub fixed_overhead_ir: f64,
}

/// Computes exact 2-point marginal Callgrind slope `(I(N2) - I(N1)) / (N2 - N1)`
/// alongside both total counts (fix `A8`).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if `n2 <= n1`.
#[expect(
    clippy::cast_precision_loss,
    reason = "instruction counts in Callgrind marginal slopes fit cleanly in f64"
)]
pub fn compute_marginal_callgrind(
    n1: u64,
    ir_n1: u64,
    n2: u64,
    ir_n2: u64,
) -> Result<MarginalCallgrindSlope, MicroError> {
    if n2 <= n1 {
        return Err(MicroError::InvalidArgument(format!(
            "2-point marginal Callgrind requires n2 ({n2}) > n1 ({n1})"
        )));
    }
    let delta_n = (n2 - n1) as f64;
    let delta_ir = ir_n2 as f64 - ir_n1 as f64;
    let marginal = delta_ir / delta_n;
    let fixed_overhead = ir_n1 as f64 - marginal * n1 as f64;
    Ok(MarginalCallgrindSlope {
        n1,
        ir_n1,
        n2,
        ir_n2,
        marginal_ir_per_unit: marginal,
        fixed_overhead_ir: fixed_overhead,
    })
}

/// Returns the default orthogonal 2-axis pairs: `Base x Matched`, `Peak x Default`,
/// and `Peak x Matched` (adding `Base x Default` only when `include_base_default` is set).
#[must_use]
pub fn selected_axis_pairs(include_base_default: bool) -> Vec<(CompileAxis, GuaranteeAxis)> {
    let mut pairs = vec![
        (CompileAxis::Base, GuaranteeAxis::Matched),
        (CompileAxis::Peak, GuaranteeAxis::Default),
        (CompileAxis::Peak, GuaranteeAxis::Matched),
    ];
    if include_base_default {
        pairs.insert(0, (CompileAxis::Base, GuaranteeAxis::Default));
    }
    pairs
}

/// Summary figures consumed by `xtask::targets` (ADR 0134).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TargetsSummary {
    /// Foxhound peak verified pages/sec across raw/handled crawl cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foxhound_pages_per_sec: Option<f64>,
    /// Spider peak verified pages/sec across matched crawl cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spider_pages_per_sec: Option<f64>,
    /// Spider peak resident memory in bytes (`memory.peak`) across matched crawl cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spider_peak_memory_bytes: Option<u64>,
    /// Spider peak resident memory in bytes keyed by site page count (`100`, `1000`, `10000`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spider_peak_bytes_by_pages: BTreeMap<u64, u64>,
    /// Foxhound peak resident memory in bytes (`memory.peak`) across matched crawl cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foxhound_peak_memory_bytes: Option<u64>,
}

/// Request parameters for [`run_competitive_campaign`].
#[derive(Clone, Debug)]
pub struct CompareRequest {
    /// Campaign name stamped on every trial record.
    pub campaign: String,
    /// Tier filter (`core` or `full`).
    pub tier: CampaignTier,
    /// Optional explicit competitor subset.
    pub competitors: Vec<String>,
    /// Scenarios to run (default: `["raw", "polite", "extraction"]`).
    pub scenarios: Vec<String>,
    /// Number of interleaved paired blocks `B` (default: `5`).
    pub blocks: u32,
    /// Pages per crawl scenario trial.
    pub pages: u64,
    /// Worker concurrency per trial.
    pub concurrency: u32,
    /// Lifecycle (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Include opt-in `Base x Default` axis cell.
    pub include_base_default: bool,
    /// Opt into `dev-isolated` execution class (`publishable = false`).
    pub allow_dev_slot: bool,
    /// Allow invalidated artifact emission instead of aborting on dev host noise.
    pub allow_invalidated_artifact: bool,
    /// Deterministic interleaving seed.
    pub seed: u64,
    /// Per-trial wall timeout.
    pub trial_timeout: Duration,
    /// Optional existing NDJSON ledger for non-destructive interleaved `--redo`.
    pub redo_ledger: Option<PathBuf>,
    /// Optional registry directory override.
    pub registry_dir: Option<PathBuf>,
    /// Optional workspace root override.
    pub workspace_root: Option<PathBuf>,
    /// Optional Proving ground binary path override.
    pub proving_ground_bin: Option<PathBuf>,
    /// Optional host lock path override.
    pub lock_path: Option<PathBuf>,
    /// Optional NDJSON raw trial ledger output path.
    pub ndjson_out: Option<PathBuf>,
    /// Optional unified JSON report output path.
    pub json_out: Option<PathBuf>,
    /// Exact reproduction command line.
    pub reproduction_command: String,
}

/// Complete Layer 3 unified competitive report JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompetitiveReport {
    /// Schema version string (`goodfetch-bench.compare.v1`).
    pub schema_version: String,
    /// Campaign identifier.
    pub campaign: String,
    /// Execution class (`strict-exclusive` or `dev-isolated`).
    pub execution_class: ExecutionClass,
    /// Whether this report is eligible for publication (`true` only under `strict-exclusive`).
    pub publishable: bool,
    /// Active host identity card.
    pub host: HostIdentity,
    /// Executed 2-axis cells `(compile_axis, guarantee_axis)`.
    pub axes: Vec<(CompileAxis, GuaranteeAxis)>,
    /// Rate card applied to Views 3 and 4.
    pub rate_card: ComputeRateCard,
    /// ADR 0025 3+1 views for every executed cell.
    pub views: Vec<CellThreePlusOneViews>,
    /// Paired-block Standings for candidate products against every rival.
    pub standings: Vec<StandingComparison>,
    /// Optional 2-point marginal Callgrind slopes (`A8`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marginal_callgrind: Vec<MarginalCallgrindSlope>,
    /// Summary bars consumed by `xtask::targets`.
    pub targets_summary: TargetsSummary,
    /// Count of raw trial records (including archived `--redo` history).
    pub total_trial_records: usize,
}

/// Runs a Layer 3 orthogonal 2-axis competitive campaign on the native [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on lock contention, host gate refusal, invalid PGO
/// disclosure, or Proving ground infrastructure failure.
pub fn run_competitive_campaign(req: &CompareRequest) -> Result<CompetitiveReport, MicroError> {
    let backend = native_backend();
    run_competitive_campaign_with_backend(req, backend.as_ref())
}

/// Runs a Layer 3 competitive campaign using an injected [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on invalid manifests, PGO overlap, or infrastructure failure.
#[expect(
    clippy::too_many_lines,
    reason = "2-axis campaign orchestrator keeps PGO checks, host session, interleaved block loop, redo merge, and report assembly cohesive"
)]
pub fn run_competitive_campaign_with_backend(
    req: &CompareRequest,
    backend: &dyn HostBackend,
) -> Result<CompetitiveReport, MicroError> {
    let workspace_root = req
        .workspace_root
        .clone()
        .unwrap_or_else(default_workspace_root);
    let registry_dir = req
        .registry_dir
        .clone()
        .unwrap_or_else(|| default_registry_dir(&workspace_root));

    let discovered = discover_competitors(&registry_dir, &workspace_root)
        .map_err(|err| MicroError::InvalidArgument(format!("discovering competitors: {err}")))?;
    let selected = filter_competitors(discovered, req.tier, &req.competitors);
    if selected.is_empty() {
        return Err(MicroError::InvalidArgument(
            "no competitors matched the requested tier/filter".to_owned(),
        ));
    }

    let axes = selected_axis_pairs(req.include_base_default);
    for comp in &selected {
        for &(compile, guarantee) in &axes {
            if let Some(profile) = comp.manifest.profiles.get(compile, guarantee) {
                disclose_profile_pgo(compile, profile).map_err(|errs| {
                    MicroError::InvalidArgument(format!(
                        "PGO fairness check failed for `{}` ({}-{}): {}",
                        comp.manifest.name,
                        compile.label(),
                        guarantee.label(),
                        errs.join("; ")
                    ))
                })?;
                build_competitor(comp, profile, Duration::from_secs(180)).map_err(|err| {
                    MicroError::WorkerFailed {
                        brick: comp.manifest.name.clone(),
                        detail: err.to_string(),
                    }
                })?;
            }
        }
    }

    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    let session = open_host_session(
        &HostSessionParams {
            lock_label: "compare",
            execution_class,
            allow_invalidated_artifact: req.allow_invalidated_artifact,
            requires_timed_gate: true,
            page_cache: PageCacheMode::Unchanged,
            quiet_cores: &[],
            lock_path: req.lock_path.as_deref(),
            build_profile: "release",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let pg = ProvingGroundHandle::start(req.seed, req.proving_ground_bin.as_deref())?;
    let mut new_records = Vec::new();
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&req.seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);
    let host_invalidation = (!session.host_warnings.is_empty()
        && !session.host_identity.is_publishable())
    .then(|| session.host_warnings.join("; "));

    let scenarios = if req.scenarios.is_empty() {
        vec![
            "raw".to_owned(),
            "polite".to_owned(),
            "extraction".to_owned(),
        ]
    } else {
        req.scenarios.clone()
    };

    for &(compile, guarantee) in &axes {
        for scenario in &scenarios {
            let eligible: Vec<&LoadedCompetitor> = selected
                .iter()
                .filter(|c| {
                    c.manifest.profiles.get(compile, guarantee).is_some()
                        && c.manifest
                            .scenarios
                            .get(scenario.as_str())
                            .is_some_and(|cap| cap.supported)
                })
                .collect();
            if eligible.is_empty() {
                continue;
            }
            for block in 0..req.blocks.max(1) {
                let mut order: Vec<usize> = (0..eligible.len()).collect();
                shuffle_indices(&mut order, &mut rng);
                for idx in order {
                    let comp = eligible[idx];
                    let Some(profile) = comp.manifest.profiles.get(compile, guarantee) else {
                        continue;
                    };
                    pg.reset_observations()?;
                    let mut spec = build_smoke_spec(
                        scenario,
                        &pg,
                        req.pages.max(1),
                        compile,
                        guarantee,
                        req.trial_timeout,
                    );
                    spec.concurrency = req.concurrency.max(1);
                    let attempt_id = format!(
                        "{}-{}-{}-{}-b{block}",
                        comp.manifest.name,
                        scenario,
                        compile.label(),
                        guarantee.label()
                    );
                    let exec = execute_trial_symmetric(
                        backend,
                        comp,
                        profile,
                        req.lifecycle,
                        &attempt_id,
                        &spec,
                    );
                    let obs = pg.observations().ok();
                    let record = build_trial_record(
                        req,
                        &session.host_identity,
                        comp,
                        scenario,
                        compile,
                        guarantee,
                        block,
                        &attempt_id,
                        &spec,
                        &exec,
                        obs.as_ref(),
                        host_invalidation.as_deref(),
                    );
                    new_records.push(record);
                }
            }
        }
    }

    let final_records = if let Some(redo_path) = &req.redo_ledger {
        let raw = std::fs::read_to_string(redo_path).map_err(|source| MicroError::Io {
            context: format!("reading redo ledger `{}`", redo_path.display()),
            source,
        })?;
        let existing =
            parse_ndjson(&raw).map_err(|err| MicroError::InvalidArgument(err.to_string()))?;
        apply_interleaved_redo(&existing, &new_records, "2026-11-30T00:00:00Z", req.seed)
            .map_err(|err| MicroError::InvalidArgument(err.to_string()))?
    } else {
        new_records
    };

    if let Some(ndjson_path) = &req.ndjson_out {
        let text = serialize_ndjson(&final_records).map_err(|source| MicroError::Json {
            context: "serializing Layer 3 NDJSON ledger".to_owned(),
            source,
        })?;
        std::fs::write(ndjson_path, text).map_err(|source| MicroError::Io {
            context: format!("writing `{}`", ndjson_path.display()),
            source,
        })?;
    }

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&final_records, &rate_card)?;
    let mut standings =
        compare_paired_blocks(&final_records, &PairedStatsConfig::confirmatory("foxhound"));
    standings.extend(compare_paired_blocks(
        &final_records,
        &PairedStatsConfig::confirmatory("collie"),
    ));
    let targets_summary = compute_targets_summary(&views);

    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        campaign: req.campaign.clone(),
        execution_class,
        publishable: execution_class.publishable() && host_invalidation.is_none(),
        host: session.host_identity,
        axes,
        rate_card,
        views,
        standings,
        marginal_callgrind: Vec::new(),
        targets_summary,
        total_trial_records: final_records.len(),
    };

    write_pretty_json(req.json_out.as_deref(), &report, "CompetitiveReport")?;

    Ok(report)
}

fn filter_competitors(
    all: Vec<LoadedCompetitor>,
    tier: CampaignTier,
    explicit: &[String],
) -> Vec<LoadedCompetitor> {
    if !explicit.is_empty() {
        return all
            .into_iter()
            .filter(|c| explicit.iter().any(|name| name == &c.manifest.name))
            .collect();
    }
    all.into_iter()
        .filter(|c| match tier {
            CampaignTier::Core => c.manifest.tier == CompetitorTier::Core,
            CampaignTier::Full => c.manifest.tier != CompetitorTier::Scaffold,
        })
        .collect()
}

fn execute_trial_symmetric(
    backend: &dyn HostBackend,
    comp: &LoadedCompetitor,
    profile: &crate::competitor::ProfileMapping,
    preferred: LifecycleKind,
    attempt_id: &str,
    spec: &AdapterTrialSpec,
) -> AdapterTrialExecution {
    let lifecycle = if comp.manifest.lifecycles.contains(&preferred) {
        preferred
    } else {
        comp.manifest
            .lifecycles
            .first()
            .copied()
            .unwrap_or(LifecycleKind::Cold)
    };
    match lifecycle {
        LifecycleKind::Cold => {
            run_cold_trial(backend, comp, profile, spec, PageCacheMode::Unchanged, &[])
                .unwrap_or_else(|err| failed_exec(lifecycle, err.to_string()))
        }
        LifecycleKind::Warm => {
            match WarmAdapterSession::start(comp, profile, Duration::from_secs(30)) {
                Ok(mut session) => {
                    let mut res = session
                        .run_trial(attempt_id, spec)
                        .unwrap_or_else(|err| failed_exec(lifecycle, err.to_string()));
                    res.surviving_children = res.surviving_children.saturating_add(session.close());
                    res
                }
                Err(err) => failed_exec(lifecycle, err.to_string()),
            }
        }
    }
}

fn failed_exec(lifecycle: LifecycleKind, detail: String) -> AdapterTrialExecution {
    AdapterTrialExecution {
        lifecycle,
        termination: RunTermination::Exited { code: Some(1) },
        usage: crate::types::ProcessTreeUsage::default(),
        surviving_children: 0,
        output: None,
        diagnostic: Some(detail),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "trial record assembly captures the complete Layer 3 pairing key and observation state"
)]
fn build_trial_record(
    req: &CompareRequest,
    host: &HostIdentity,
    comp: &LoadedCompetitor,
    scenario: &str,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
    block: u32,
    attempt_id: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: Option<&serde_json::Value>,
    host_invalidation: Option<&str>,
) -> Layer3TrialRecord {
    let observed_200 = observations
        .and_then(|obs| ReceivedRequests::read(obs).ok())
        .map_or(0, |r| {
            r.of_the_case()
                .filter(|req| req.status == Some(200))
                .count() as u64
        });
    let adapter_reported = exec.output.as_ref().map_or(0, |o| o.pages_fetched);
    let verified = observed_200.min(adapter_reported.max(observed_200));
    let false_success = adapter_reported.saturating_sub(observed_200);
    let same_work_ok = verified >= spec.expected_pages;
    let oracle_ok = observed_200 >= spec.expected_pages && false_success == 0;
    let timed_out = matches!(exec.termination, RunTermination::TimedOut);
    let wall_ms = (exec.usage.wall_seconds * 1000.0).max(0.001);
    let invalidation = match host_invalidation {
        Some(reason) => InvalidationState::InvalidatedHost {
            reason: reason.to_owned(),
        },
        None => InvalidationState::Valid,
    };

    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key: PairingKey {
            campaign: req.campaign.clone(),
            product_version: comp.manifest.version.clone(),
            commit: "workspace".to_owned(),
            run_id: format!("run-{}", req.seed),
            host_id: host.hardware.clone(),
            compile_axis: compile,
            guarantee_axis: guarantee,
            concurrency: spec.concurrency,
            block,
            task: "primary".to_owned(),
            arm: comp.manifest.name.clone(),
            attempt_id: attempt_id.to_owned(),
        },
        family: scenario.to_owned(),
        product: comp.manifest.name.clone(),
        lifecycle: exec.lifecycle,
        window_ms: wall_ms,
        wall_ms,
        verified_results: verified,
        false_success_count: false_success,
        same_work_ok,
        oracle_ok,
        timed_out,
        failed_reason: exec.diagnostic.clone(),
        usage: exec.usage,
        surviving_children: exec.surviving_children,
        open_loop: None,
        latency_histogram: None,
        invalidation,
        archived: false,
        archived_at_utc: None,
        redo_generation: 0,
        redo_seed: None,
        extraction_f1: None,
        extraction_rouge_lsum: None,
    }
}

/// Extracts Foxhound throughput and Spider peak memory bars for `xtask::targets`.
#[must_use]
pub fn compute_targets_summary(views: &[CellThreePlusOneViews]) -> TargetsSummary {
    let mut summary = TargetsSummary::default();
    let mut best_by_arm: BTreeMap<&str, (f64, u64)> = BTreeMap::new();
    for view in views {
        if !view.invalidation.is_valid() || view.view1_raw.verified_results == 0 {
            continue;
        }
        let entry = best_by_arm.entry(view.arm.as_str()).or_insert((0.0, 0));
        if view.view1_raw.throughput_verified_per_sec > entry.0 {
            entry.0 = view.view1_raw.throughput_verified_per_sec;
        }
        if view.view2_per_verified.peak_memory_bytes > entry.1 {
            entry.1 = view.view2_per_verified.peak_memory_bytes;
        }
    }
    if let Some(&(rate, mem)) = best_by_arm.get("foxhound") {
        summary.foxhound_pages_per_sec = (rate > 0.0).then_some(rate);
        summary.foxhound_peak_memory_bytes = (mem > 0).then_some(mem);
    }
    if let Some(&(rate, mem)) = best_by_arm.get("spider") {
        summary.spider_pages_per_sec = (rate > 0.0).then_some(rate);
        summary.spider_peak_memory_bytes = (mem > 0).then_some(mem);
    }
    summary
}

fn shuffle_indices(indices: &mut [usize], rng: &mut ChaCha20Rng) {
    for i in (1..indices.len()).rev() {
        let j = usize::try_from(rng.next_u64()).unwrap_or(0) % (i + 1);
        indices.swap(i, j);
    }
}
