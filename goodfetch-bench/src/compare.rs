//! Orthogonal 2-axis Layer 3 competitive campaign engine (`Base | Peak` x
//! `Default | Matched`), 2-point marginal Callgrind (`I(N2) - I(N1)`), and
//! unified report output (spec #4144, ticket #4174).
//!
//! Size: one concern — the Layer 3 competitive campaign orchestrator
//! (interleaved block execution, `--redo` ledger merge, trial record
//! construction, and unified report assembly) kept together in one module.
//!
//! Executes interleaved paired blocks inside Spec 1's [`HostBackend`] (zero
//! trial retries, per-attempt Proving ground reset, non-destructive interleaved
//! `--redo`), emits raw NDJSON trials + ADR 0025 3+1 views + paired-block
//! Standings + `targets_summary` for `xtask::targets`.
#![expect(
    clippy::disallowed_methods,
    reason = "competitive campaign runner manages output files and seeds synchronously (STYLE.md)"
)]

pub mod collie;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use goodfetch_test_support::ReceivedRequests;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
use crate::session::{
    HostSessionParams, format_utc_now, native_backend, open_host_session, resolve_git_head_sha,
    write_pretty_json,
};
use crate::stats::{PairedStatsConfig, StandingComparison, compare_campaign_arms};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    RedoInvalidationReason, apply_interleaved_redo, parse_ndjson, serialize_ndjson,
};
use crate::types::{ExecutionClass, NetworkLatencyProfile, PageCacheMode, RunTermination};
use crate::validate::{build_smoke_spec, matches_scenario_host};
use crate::views::{CellThreePlusOneViews, ComputeRateCard, build_views};

/// Schema version stamped on every Layer 3 unified competitive report.
pub const COMPETITIVE_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.layer3.report.v1";

/// Default Layer 3 Proving ground seed (strictly disjoint from Layer 1 and held-out PGO).
pub const DEFAULT_COMPARE_SEED: u64 = 4144;

/// Default path of the unified `goodfetch-bench compare` JSON report, aligned
/// with `xtask targets report` (`xtask/src/targets.rs`) and `just targets` (#4446).
pub const DEFAULT_COMPARE_REPORT: &str = "target/bench/compare-report.json";

/// Early-exit CLI flag invoked on shipped Collie/Foxhound executables to read
/// compile-time [`ShippedBinaryBuildInfo`] JSON (spec #4660, tickets #4716 and #4717).
pub const BUILD_INFO_JSON_FLAG: &str = "--build-info-json";

/// Compile-time metadata emitted by a shipped Product executable on
/// `--build-info-json` (spec #4660, tickets #4716 and #4717).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShippedBinaryBuildInfo {
    /// Compiled global allocator (`mimalloc`, `system`, etc.).
    pub allocator: String,
    /// Cargo build profile (`release`, `debug`, etc.).
    pub profile: String,
    /// Lowercase SHA-256 hex digest of the active PGO profile, or `None` when PGO is off.
    pub pgo_corpus_sha256: Option<String>,
    /// Whether linker symbol ordering was enabled at link time.
    pub symbol_ordering: bool,
    /// Rust compilation target triple.
    pub target_triple: String,
    /// Git commit SHA baked into the binary at build time.
    pub commit_sha: String,
    /// Whether the source tree had uncommitted changes when built.
    pub tree_dirty: bool,
}

/// Verified shipped executable path and its parsed `--build-info-json` metadata (#4717).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedShippedBinary {
    /// Requested compile axis (`base` or `peak`).
    pub axis: CompileAxis,
    /// Path to the verified executable.
    pub path: PathBuf,
    /// Parsed compile-time build metadata reported by `--build-info-json`.
    pub build_info: ShippedBinaryBuildInfo,
}

/// Shipped `Base` and `Peak` executable metadata recorded on a Layer 3 campaign report (#4717).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShippedBinariesMetadata {
    /// Verified shipped `Base` executable (`--base-bin`), when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<VerifiedShippedBinary>,
    /// Verified shipped `Peak` executable (`--peak-bin`), when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<VerifiedShippedBinary>,
}

/// Host-identity `soft.transient_notes` key storing the verified `--base-bin`
/// [`VerifiedShippedBinary`] JSON payload (#4717).
pub const SHIPPED_BASE_BUILD_INFO_NOTE: &str = "shipped_base_build_info";

/// Host-identity `soft.transient_notes` key storing the verified `--peak-bin`
/// [`VerifiedShippedBinary`] JSON payload (#4717).
pub const SHIPPED_PEAK_BUILD_INFO_NOTE: &str = "shipped_peak_build_info";

impl ShippedBinariesMetadata {
    /// Returns `true` when neither `--base-bin` nor `--peak-bin` was recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.base.is_none() && self.peak.is_none()
    }

    /// Returns the verified shipped binary matching `axis`, if one was supplied.
    #[must_use]
    pub fn for_axis(&self, axis: CompileAxis) -> Option<&VerifiedShippedBinary> {
        match axis {
            CompileAxis::Base => self.base.as_ref(),
            CompileAxis::Peak => self.peak.as_ref(),
        }
    }

    /// Records verified shipped binary metadata into the campaign [`HostIdentity`]
    /// card so every serialized [`CompetitiveReport`] carries the verified
    /// `--build-info-json` payloads (#4717).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::Json`] if serialization fails.
    pub fn record_into_host(&self, host: &mut HostIdentity) -> Result<(), MicroError> {
        for (note_key, version_key, entry) in [
            (
                SHIPPED_BASE_BUILD_INFO_NOTE,
                "shipped-base-bin",
                self.base.as_ref(),
            ),
            (
                SHIPPED_PEAK_BUILD_INFO_NOTE,
                "shipped-peak-bin",
                self.peak.as_ref(),
            ),
        ] {
            if let Some(verified) = entry {
                let encoded =
                    serde_json::to_string(verified).map_err(|source| MicroError::Json {
                        context: format!("serializing `{note_key}` shipped binary metadata"),
                        source,
                    })?;
                host.soft
                    .transient_notes
                    .insert(note_key.to_owned(), encoded);
                let pgo_label = verified
                    .build_info
                    .pgo_corpus_sha256
                    .as_deref()
                    .unwrap_or("none");
                host.soft.pinned_versions.insert(
                    version_key.to_owned(),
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
        Ok(())
    }

    /// Extracts verified shipped binary metadata recorded on a campaign [`HostIdentity`].
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::Json`] if a recorded entry cannot be parsed.
    pub fn from_host(host: &HostIdentity) -> Result<Self, MicroError> {
        let parse = |key: &str| -> Result<Option<VerifiedShippedBinary>, MicroError> {
            host.soft
                .transient_notes
                .get(key)
                .map(|raw| {
                    serde_json::from_str::<VerifiedShippedBinary>(raw).map_err(|source| {
                        MicroError::Json {
                            context: format!("parsing `{key}` shipped binary metadata"),
                            source,
                        }
                    })
                })
                .transpose()
        };
        Ok(Self {
            base: parse(SHIPPED_BASE_BUILD_INFO_NOTE)?,
            peak: parse(SHIPPED_PEAK_BUILD_INFO_NOTE)?,
        })
    }
}

/// Invokes `<bin> --build-info-json` and parses its compile-time
/// [`ShippedBinaryBuildInfo`] JSON payload (#4717).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if the executable cannot be spawned,
/// exits non-zero, emits non-UTF-8 or malformed JSON, or leaves mandatory
/// metadata fields empty.
pub fn probe_shipped_binary_build_info(bin: &Path) -> Result<ShippedBinaryBuildInfo, MicroError> {
    let output = Command::new(bin)
        .arg(BUILD_INFO_JSON_FLAG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| {
            MicroError::InvalidArgument(format!(
                "failed to invoke `{}` {BUILD_INFO_JSON_FLAG}: {err}",
                bin.display()
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MicroError::InvalidArgument(format!(
            "shipped binary `{}` {BUILD_INFO_JSON_FLAG} exited with {}: {}",
            bin.display(),
            output.status,
            stderr.trim()
        )));
    }
    let stdout = std::str::from_utf8(&output.stdout).map_err(|err| {
        MicroError::InvalidArgument(format!(
            "shipped binary `{}` {BUILD_INFO_JSON_FLAG} emitted non-UTF-8 output: {err}",
            bin.display()
        ))
    })?;
    let info: ShippedBinaryBuildInfo = serde_json::from_str(stdout.trim()).map_err(|err| {
        MicroError::InvalidArgument(format!(
            "parsing `{}` {BUILD_INFO_JSON_FLAG} payload: {err}",
            bin.display()
        ))
    })?;
    for (field, value) in [
        ("allocator", info.allocator.as_str()),
        ("profile", info.profile.as_str()),
        ("target_triple", info.target_triple.as_str()),
        ("commit_sha", info.commit_sha.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(MicroError::InvalidArgument(format!(
                "shipped binary `{}` reported empty `{field}` in {BUILD_INFO_JSON_FLAG}",
                bin.display()
            )));
        }
    }
    Ok(info)
}

/// Probes `bin` via `--build-info-json` and, on publishable runs, enforces a
/// clean working tree (`tree_dirty == false`), `commit_sha == expected_head`,
/// release optimization profile, and compile-axis build metadata parity
/// (`Base` without PGO/symbol ordering; `Peak` with held-out PGO and `mimalloc`).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if probing fails or any publishable
/// verification gate is violated.
pub fn verify_shipped_binary(
    bin: &Path,
    axis: CompileAxis,
    expected_head: &str,
    publishable: bool,
) -> Result<VerifiedShippedBinary, MicroError> {
    let build_info = probe_shipped_binary_build_info(bin)?;
    if publishable {
        if build_info.tree_dirty {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses dirty `{}` shipped binary `{}` (`tree_dirty == true`)",
                axis.label(),
                bin.display()
            )));
        }
        let head = expected_head.trim();
        if head.is_empty() || head == "unknown" || build_info.commit_sha != head {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses `{}` shipped binary `{}`: commit_sha `{}` != HEAD `{head}`",
                axis.label(),
                bin.display(),
                build_info.commit_sha
            )));
        }
        if build_info.profile.eq_ignore_ascii_case("debug")
            || build_info.profile.eq_ignore_ascii_case("dev")
        {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses `{}` shipped binary `{}` built with non-release profile `{}`",
                axis.label(),
                bin.display(),
                build_info.profile
            )));
        }
        match axis {
            CompileAxis::Base => {
                if build_info.pgo_corpus_sha256.is_some() {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `base` shipped binary `{}` with PGO enabled (`pgo_corpus_sha256` present)",
                        bin.display()
                    )));
                }
                if build_info.symbol_ordering {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `base` shipped binary `{}` with `symbol_ordering == true`",
                        bin.display()
                    )));
                }
            }
            CompileAxis::Peak => {
                let has_pgo = build_info
                    .pgo_corpus_sha256
                    .as_deref()
                    .is_some_and(|sha| !sha.trim().is_empty());
                if !has_pgo {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `peak` shipped binary `{}` without `pgo_corpus_sha256`",
                        bin.display()
                    )));
                }
                if !build_info.allocator.eq_ignore_ascii_case("mimalloc") {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `peak` shipped binary `{}` using allocator `{}` (expected `mimalloc`)",
                        bin.display(),
                        build_info.allocator
                    )));
                }
            }
        }
    }
    Ok(VerifiedShippedBinary {
        axis,
        path: bin.to_path_buf(),
        build_info,
    })
}

/// Verifies any explicitly supplied `--base-bin` and `--peak-bin` executables
/// before executing Layer 3 trials (#4717).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if either supplied binary fails
/// `--build-info-json` probing or publishable verification.
pub fn verify_requested_shipped_binaries(
    base_bin: Option<&Path>,
    peak_bin: Option<&Path>,
    expected_head: &str,
    publishable: bool,
) -> Result<ShippedBinariesMetadata, MicroError> {
    let base = base_bin
        .map(|path| verify_shipped_binary(path, CompileAxis::Base, expected_head, publishable))
        .transpose()?;
    let peak = peak_bin
        .map(|path| verify_shipped_binary(path, CompileAxis::Peak, expected_head, publishable))
        .transpose()?;
    Ok(ShippedBinariesMetadata { base, peak })
}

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
#[expect(
    clippy::struct_excessive_bools,
    reason = "campaign request exposes independent boolean CLI switches (include_base_default, allow_dev_slot, allow_invalidated_artifact, netem)"
)]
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
    /// Network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub network_profile: NetworkLatencyProfile,
    /// Require Linux kernel `tc netem` shaper (fails closed with `UnsupportedOnOs` if unavailable).
    pub netem: bool,
    /// Deterministic interleaving seed.
    pub seed: u64,
    /// Per-trial wall timeout.
    pub trial_timeout: Duration,
    /// Optional existing NDJSON ledger for non-destructive interleaved `--redo`.
    pub redo_ledger: Option<PathBuf>,
    /// Mandatory typed invalidation reason whenever `redo_ledger` is supplied.
    pub redo_reason: Option<RedoInvalidationReason>,
    /// Optional Layer 2 Collie ablation JSON report (`#2319`) supplying
    /// `/plain` Interception and Egress relay costs for the Collie price table (`#2440`).
    pub collie_ablation: Option<PathBuf>,
    /// Optional explicit shipped `Base` executable verified via `--build-info-json` (#4717).
    pub base_bin: Option<PathBuf>,
    /// Optional explicit shipped `Peak` executable verified via `--build-info-json` (#4717).
    pub peak_bin: Option<PathBuf>,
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
    /// Schema version string (`goodfetch-bench.layer3.report.v1`).
    pub schema_version: String,
    /// Git commit SHA at which this competitive campaign ran.
    pub commit: String,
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
    /// Collie Guard-on vs Guard-off scenario report, Guard gap, actionability
    /// probe counts, Collie price table, and non-blocking targets (`#2440`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collie_scenario: Option<collie::CollieScenarioReport>,
    /// Count of raw trial records (including archived `--redo` history).
    pub total_trial_records: usize,
}

impl CompetitiveReport {
    /// Renders the Collie Guard-on vs Guard-off scenario Markdown report when
    /// this campaign included active `"collie"` scenario trials (`#2440`).
    #[must_use]
    pub fn format_collie_markdown(&self) -> Option<String> {
        self.collie_scenario
            .as_ref()
            .map(collie::CollieScenarioReport::format_markdown)
    }

    /// Returns the verified shipped `Base` and `Peak` executable `BuildInfo`
    /// metadata recorded into this campaign report (#4717).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::Json`] if recorded shipped-binary metadata is malformed.
    pub fn shipped_binaries(&self) -> Result<ShippedBinariesMetadata, MicroError> {
        ShippedBinariesMetadata::from_host(&self.host)
    }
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
pub fn run_competitive_campaign_with_backend(
    req: &CompareRequest,
    backend: &dyn HostBackend,
) -> Result<CompetitiveReport, MicroError> {
    run_competitive_campaign_with_backend_locked(req, backend, false)
}

#[expect(
    clippy::too_many_lines,
    reason = "2-axis campaign orchestrator keeps PGO checks, host session, interleaved block loop, redo merge, and report assembly cohesive"
)]
pub(crate) fn run_competitive_campaign_with_backend_locked(
    req: &CompareRequest,
    backend: &dyn HostBackend,
    lock_already_held: bool,
) -> Result<CompetitiveReport, MicroError> {
    if req.redo_ledger.is_some() && req.redo_reason.is_none() {
        return Err(MicroError::InvalidArgument(
            "--redo requires a typed --redo-reason (`host_invalidated`, `network_shaper_invalidated`, or `infrastructure_fault`)".to_owned(),
        ));
    }
    if req.redo_ledger.is_none() && req.redo_reason.is_some() {
        return Err(MicroError::InvalidArgument(
            "--redo-reason may only be supplied together with --redo <ledger>".to_owned(),
        ));
    }

    let collie_page_load_readings = req
        .collie_ablation
        .as_deref()
        .map(collie::load_collie_ablation_readings)
        .transpose()?;

    let workspace_root = req
        .workspace_root
        .clone()
        .unwrap_or_else(default_workspace_root);
    let commit_sha = resolve_git_head_sha(&workspace_root);
    let execution_class = if req.allow_dev_slot {
        ExecutionClass::DevIsolated
    } else {
        ExecutionClass::StrictExclusive
    };
    let shipped_binaries = verify_requested_shipped_binaries(
        req.base_bin.as_deref(),
        req.peak_bin.as_deref(),
        &commit_sha,
        execution_class.publishable(),
    )?;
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

    let network_shaper = req
        .network_profile
        .resolve_shaper_mode(req.netem)
        .map_err(MicroError::InvalidArgument)?;
    let session = open_host_session(
        &HostSessionParams {
            lock_label: "compare",
            execution_class,
            allow_invalidated_artifact: req.allow_invalidated_artifact,
            requires_timed_gate: true,
            lock_already_held,
            page_cache: PageCacheMode::Unchanged,
            network_shaper,
            quiet_cores: &[],
            lock_path: req.lock_path.as_deref(),
            build_profile: "auto",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let pg = ProvingGroundHandle::start_with_network(
        req.seed,
        req.proving_ground_bin.as_deref(),
        req.network_profile,
        network_shaper,
    )?;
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
            // Maintain one persistent warm session per eligible competitor across
            // all blocks of this (axis, scenario) cell so warm trials reuse the
            // process instead of restarting on every trial (F5).
            let mut warm_sessions: BTreeMap<String, WarmAdapterSession> = BTreeMap::new();
            let mut warm_start_errors: BTreeMap<String, String> = BTreeMap::new();
            if req.lifecycle == LifecycleKind::Warm {
                for comp in &eligible {
                    if !comp.manifest.lifecycles.contains(&LifecycleKind::Warm) {
                        continue;
                    }
                    let Some(profile) = comp.manifest.profiles.get(compile, guarantee) else {
                        continue;
                    };
                    match WarmAdapterSession::start_with_class(
                        backend,
                        comp,
                        profile,
                        &[],
                        PageCacheMode::Unchanged,
                        Duration::from_secs(30),
                        execution_class,
                    ) {
                        Ok(warm) => {
                            warm_sessions.insert(comp.manifest.name.clone(), warm);
                        }
                        Err(err) => {
                            warm_start_errors.insert(comp.manifest.name.clone(), err.to_string());
                        }
                    }
                }
            }

            let extraction_answers = if scenario == "extraction" {
                pg.get_json::<goodfetch_test_support::ArticleAnswers>(&format!(
                    "{}/{}",
                    goodfetch_test_support::ROUTES.article_answers,
                    req.pages.max(1)
                ))
                .ok()
            } else {
                None
            };

            let mut scheduled_rows: Vec<(
                &LoadedCompetitor,
                String,
                Option<collie::CollieGuardMode>,
            )> = Vec::new();
            for comp in &eligible {
                if scenario == collie::COLLIE_SCENARIO_NAME {
                    for (arm, mode) in collie::expand_collie_competitor_rows(&comp.manifest.name) {
                        scheduled_rows.push((comp, arm, Some(mode)));
                    }
                } else {
                    scheduled_rows.push((comp, comp.manifest.name.clone(), None));
                }
            }

            let cell_records_start = new_records.len();
            for block in 0..req.blocks.max(1) {
                let mut order: Vec<usize> = (0..scheduled_rows.len()).collect();
                shuffle_indices(&mut order, &mut rng);
                for idx in order {
                    let (comp, ref arm_name, guard_mode) = scheduled_rows[idx];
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
                    if matches!(comp.manifest.name.as_str(), "foxhound" | "collie")
                        && let Some(verified) = shipped_binaries.for_axis(compile)
                    {
                        spec.extra.insert(
                            "shipped_bin".to_owned(),
                            serde_json::Value::String(verified.path.display().to_string()),
                        );
                    }
                    if let Some(mode) = guard_mode {
                        apply_collie_scenario_spec(&mut spec, mode);
                    }
                    let attempt_id = format!(
                        "{arm_name}-{scenario}-{}-{}-b{block}",
                        compile.label(),
                        guarantee.label()
                    );
                    let exec = execute_trial_symmetric(
                        backend,
                        comp,
                        profile,
                        req.lifecycle,
                        &mut warm_sessions,
                        &warm_start_errors,
                        &attempt_id,
                        &spec,
                    );
                    let obs = pg.observations().ok();
                    let record = build_trial_record(
                        req,
                        &commit_sha,
                        &session.host_identity,
                        comp,
                        arm_name,
                        scenario,
                        compile,
                        guarantee,
                        block,
                        &attempt_id,
                        &spec,
                        &exec,
                        obs.as_ref(),
                        extraction_answers.as_ref(),
                        host_invalidation.as_deref(),
                    );
                    new_records.push(record);
                }
            }

            for (comp_name, warm) in warm_sessions {
                let survivors = warm.close();
                if survivors > 0 {
                    propagate_warm_close_orphans(
                        &mut new_records[cell_records_start..],
                        &comp_name,
                        survivors,
                    );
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
        let now_utc = format_utc_now();
        apply_interleaved_redo(&existing, &new_records, &now_utc, req.seed, req.redo_reason)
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
    let stats_cfg = PairedStatsConfig::confirmatory("foxhound")
        .with_execution_class(execution_class)
        .with_rate_card(rate_card.clone());
    let standings = compare_campaign_arms(
        &final_records,
        &["foxhound", "collie", collie::COLLIE_GUARD_OFF_ARM],
        &stats_cfg,
    );
    let targets_summary = compute_targets_summary(&views, req.pages.max(1));
    let collie_scenario =
        collie::build_collie_scenario_report(&final_records, collie_page_load_readings.as_ref());

    let mut host_identity = session.host_identity;
    shipped_binaries.record_into_host(&mut host_identity)?;

    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        commit: commit_sha,
        campaign: req.campaign.clone(),
        execution_class,
        publishable: execution_class.publishable() && host_invalidation.is_none(),
        host: host_identity,
        axes,
        rate_card,
        views,
        standings,
        marginal_callgrind: Vec::new(),
        targets_summary,
        collie_scenario,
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

#[expect(
    clippy::too_many_arguments,
    reason = "symmetric trial execution threads backend, competitor, profile, warm session pool, and spec"
)]
fn execute_trial_symmetric(
    backend: &dyn HostBackend,
    comp: &LoadedCompetitor,
    profile: &crate::competitor::ProfileMapping,
    preferred: LifecycleKind,
    warm_sessions: &mut BTreeMap<String, WarmAdapterSession>,
    warm_start_errors: &BTreeMap<String, String>,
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
            if let Some(session) = warm_sessions.get_mut(&comp.manifest.name) {
                session
                    .run_trial(attempt_id, spec)
                    .unwrap_or_else(|err| failed_exec(lifecycle, err.to_string()))
            } else {
                let err = warm_start_errors
                    .get(&comp.manifest.name)
                    .cloned()
                    .unwrap_or_else(|| "warm session unavailable".to_owned());
                failed_exec(lifecycle, err)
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

/// Propagates any non-zero surviving-child count returned by
/// [`WarmAdapterSession::close`] into every warm trial recorded for `product`
/// in the current cell, failing those blocks and the cell (#4719).
pub(crate) fn propagate_warm_close_orphans(
    cell_records: &mut [Layer3TrialRecord],
    product: &str,
    surviving_children: u32,
) {
    if surviving_children == 0 {
        return;
    }
    let reason = format!(
        "warm session for `{product}` left {surviving_children} surviving child process(es) after quit"
    );
    for rec in cell_records {
        if rec.product == product && rec.lifecycle == LifecycleKind::Warm {
            rec.surviving_children = rec.surviving_children.saturating_add(surviving_children);
            match &mut rec.failed_reason {
                Some(existing) => {
                    existing.push_str("; ");
                    existing.push_str(&reason);
                }
                None => rec.failed_reason = Some(reason.clone()),
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "trial record assembly captures the complete Layer 3 pairing key and observation state"
)]
pub(crate) fn build_trial_record(
    req: &CompareRequest,
    commit: &str,
    host: &HostIdentity,
    comp: &LoadedCompetitor,
    arm_name: &str,
    scenario: &str,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
    block: u32,
    attempt_id: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: Option<&serde_json::Value>,
    extraction_answers: Option<&goodfetch_test_support::ArticleAnswers>,
    host_invalidation: Option<&str>,
) -> Layer3TrialRecord {
    let observed_200 = observations
        .and_then(|obs| ReceivedRequests::read(obs).ok())
        .map_or(0, |r| {
            let distinct: std::collections::BTreeSet<(&str, &str)> = r
                .of_the_case()
                .filter(|req| {
                    req.status == Some(200)
                        && matches_scenario_host(scenario, &req.host, &req.target)
                })
                .map(|req| (req.host.as_str(), req.target.as_str()))
                .collect();
            distinct.len() as u64
        });
    let adapter_ok = exec.output.as_ref().is_some_and(|o| o.ok);
    let adapter_reported = exec.output.as_ref().map_or(0, |o| o.pages_fetched);
    let collie_actions = exec.output.as_ref().and_then(|o| o.collie_actions.clone());
    let (verified, false_success, same_work_ok, oracle_ok, collie_same_work_err) =
        evaluate_trial_verification(
            arm_name,
            scenario,
            spec,
            adapter_ok,
            adapter_reported,
            observed_200,
            collie_actions.as_ref(),
        );
    let timed_out = matches!(exec.termination, RunTermination::TimedOut);
    let failed_reason = exec
        .diagnostic
        .clone()
        .or(collie_same_work_err)
        .or_else(|| {
            exec.output.as_ref().and_then(|o| {
                if o.ok {
                    None
                } else {
                    Some(
                        o.error
                            .clone()
                            .unwrap_or_else(|| "adapter reported ok=false".to_owned()),
                    )
                }
            })
        });
    let (extraction_f1, extraction_rouge_lsum) =
        compute_extraction_scores(scenario, exec, extraction_answers);
    let wall_ms = (exec.usage.wall_seconds * 1000.0).max(0.001);
    let invalidation = match host_invalidation {
        Some(reason) => InvalidationState::InvalidatedHost {
            reason: reason.to_owned(),
        },
        None => InvalidationState::Valid,
    };

    let workload_digest = compute_workload_digest(
        scenario,
        req.pages,
        spec.concurrency,
        req.network_profile,
        exec.lifecycle,
        compile,
        guarantee,
    );

    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key: PairingKey {
            campaign: req.campaign.clone(),
            product_version: comp.manifest.version.clone(),
            commit: commit.to_owned(),
            run_id: format!("run-{}", req.seed),
            host_id: host.host_hard_hash.clone(),
            workload_digest,
            compile_axis: compile,
            guarantee_axis: guarantee,
            concurrency: spec.concurrency,
            block,
            task: "primary".to_owned(),
            arm: arm_name.to_owned(),
            attempt_id: attempt_id.to_owned(),
        },
        family: scenario.to_owned(),
        product: comp.manifest.name.clone(),
        lifecycle: exec.lifecycle,
        network_profile: req.network_profile,
        window_ms: wall_ms,
        wall_ms,
        verified_results: verified,
        false_success_count: false_success,
        same_work_ok,
        oracle_ok,
        timed_out,
        failed_reason,
        usage: exec.usage.clone(),
        surviving_children: exec.surviving_children,
        open_loop: None,
        latency_histogram: None,
        invalidation,
        archived: false,
        archived_at_utc: None,
        redo_generation: 0,
        redo_seed: None,
        redo_reason: None,
        extraction_f1,
        extraction_rouge_lsum,
        collie_actions,
    }
}

fn compute_workload_digest(
    scenario: &str,
    pages: u64,
    concurrency: u32,
    network_profile: NetworkLatencyProfile,
    lifecycle: LifecycleKind,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(scenario.as_bytes());
    hasher.update(b"|");
    hasher.update(pages.to_le_bytes());
    hasher.update(b"|");
    hasher.update(concurrency.to_le_bytes());
    hasher.update(b"|");
    hasher.update(network_profile.proving_ground_arg().as_bytes());
    hasher.update(b"|");
    hasher.update(lifecycle.label().as_bytes());
    hasher.update(b"|");
    hasher.update(compile.label().as_bytes());
    hasher.update(b"|");
    hasher.update(guarantee.label().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn evaluate_trial_verification(
    arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    adapter_reported: u64,
    observed_200: u64,
    collie_actions: Option<&collie::CollieActionSummary>,
) -> (u64, u64, bool, bool, Option<String>) {
    if scenario != collie::COLLIE_SCENARIO_NAME {
        let verified = if adapter_ok {
            observed_200.min(adapter_reported)
        } else {
            0
        };
        let false_success = if adapter_ok {
            adapter_reported.saturating_sub(observed_200)
        } else {
            0
        };
        let same_work_ok = adapter_ok && verified >= spec.expected_pages;
        let oracle_ok = adapter_ok && observed_200 >= spec.expected_pages && false_success == 0;
        return (verified, false_success, same_work_ok, oracle_ok, None);
    }
    let expected_mode = expected_guard_mode_for_spec(arm_name, spec);
    let Some(summary) = collie_actions else {
        return (
            0,
            0,
            false,
            false,
            Some(format!(
                "collie scenario trial for `{arm_name}` omitted `collie_actions` summary"
            )),
        );
    };
    let verdict =
        collie::verify_collie_same_work(arm_name, expected_mode, spec.expected_pages, summary);
    let ok = adapter_ok && verdict.ok;
    let verified_pages = if ok {
        summary.actionability_pages_right
    } else {
        0
    };
    let wrong_pages = summary
        .actionability_pages_ran
        .saturating_sub(summary.actionability_pages_right);
    (verified_pages, wrong_pages, ok, ok, verdict.reason)
}

fn apply_collie_scenario_spec(spec: &mut AdapterTrialSpec, mode: collie::CollieGuardMode) {
    let tasks = collie::collie_actionability_tasks();
    spec.expected_pages = tasks.len() as u64;
    spec.render_js = true;
    spec.extra.insert(
        "guard_mode".to_owned(),
        serde_json::Value::String(mode.label().to_owned()),
    );
    spec.extra
        .insert("force".to_owned(), serde_json::Value::Bool(mode.force()));
    spec.extra.insert(
        "action_timeout_ms".to_owned(),
        serde_json::json!(collie::COLLIE_ACTION_TIMEOUT_MS),
    );
    if let Ok(plan_json) = serde_json::to_value(&tasks) {
        spec.extra.insert("plan".to_owned(), plan_json);
    }
}

fn expected_guard_mode_for_spec(
    arm_name: &str,
    spec: &AdapterTrialSpec,
) -> collie::CollieGuardMode {
    if let Some(raw) = spec
        .extra
        .get("guard_mode")
        .and_then(serde_json::Value::as_str)
    {
        match raw {
            "guard-off" => return collie::CollieGuardMode::GuardOff,
            "guard-on" => return collie::CollieGuardMode::GuardOn,
            _ => {}
        }
    }
    if arm_name.ends_with("-guard-off")
        || spec.extra.get("force").and_then(serde_json::Value::as_bool) == Some(true)
    {
        collie::CollieGuardMode::GuardOff
    } else {
        collie::CollieGuardMode::GuardOn
    }
}

fn compute_extraction_scores(
    scenario: &str,
    exec: &AdapterTrialExecution,
    answers: Option<&goodfetch_test_support::ArticleAnswers>,
) -> (Option<f64>, Option<f64>) {
    if scenario != "extraction" {
        return (None, None);
    }
    let (Some(output), Some(answers)) = (&exec.output, answers) else {
        return (None, None);
    };
    if answers.pages.is_empty() {
        return (None, None);
    }
    let mut f1_sum = 0.0_f64;
    let mut rouge_sum = 0.0_f64;
    let mut scored = 0_u64;
    for answer in &answers.pages {
        if let Some(item) = output
            .items
            .iter()
            .find(|item| item.url.ends_with(&answer.path))
        {
            let pred = item.main_text.as_deref().unwrap_or("");
            let gold = [goodfetch_test_support::CorpusBlock {
                kind: goodfetch_test_support::CorpusBlockKind::Paragraph,
                text: answer.title.clone(),
            }];
            let page_score = crate::extraction::score_page(pred, &gold);
            f1_sum += page_score.f1;
            rouge_sum += page_score.rouge_lsum;
            scored += 1;
        }
    }
    if scored == 0 {
        return (None, None);
    }
    #[expect(clippy::cast_precision_loss, reason = "scored page count fits in f64")]
    let denom = scored as f64;
    (Some(f1_sum / denom), Some(rouge_sum / denom))
}

/// Extracts Foxhound throughput and Spider peak memory bars for `xtask::targets`.
#[must_use]
pub fn compute_targets_summary(views: &[CellThreePlusOneViews], site_pages: u64) -> TargetsSummary {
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
        if let Some(peak) = view.view2_per_verified.peak_memory_bytes.copied_value()
            && peak > entry.1
        {
            entry.1 = peak;
        }
    }
    if let Some(&(rate, mem)) = best_by_arm.get("foxhound") {
        summary.foxhound_pages_per_sec = (rate > 0.0).then_some(rate);
        summary.foxhound_peak_memory_bytes = (mem > 0).then_some(mem);
    }
    if let Some(&(rate, mem)) = best_by_arm.get("spider") {
        summary.spider_pages_per_sec = (rate > 0.0).then_some(rate);
        summary.spider_peak_memory_bytes = (mem > 0).then_some(mem);
        if mem > 0 && site_pages > 0 {
            summary.spider_peak_bytes_by_pages.insert(site_pages, mem);
        }
    }
    summary
}

fn shuffle_indices(indices: &mut [usize], rng: &mut ChaCha20Rng) {
    for i in (1..indices.len()).rev() {
        let j = usize::try_from(rng.next_u64()).unwrap_or(0) % (i + 1);
        indices.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AdapterTrialOutput;
    use crate::backend::IdentityContext;
    use crate::competitor::{default_registry_dir, default_workspace_root, load_competitor_dir};
    use crate::types::{NetworkShaperMode, OptimizationFlag, PgoDisclosure};

    fn test_compare_request(
        ws: PathBuf,
        competitor: &str,
        scenario: &str,
        pages: u64,
        seed: u64,
    ) -> CompareRequest {
        CompareRequest {
            campaign: "test".to_owned(),
            tier: CampaignTier::Core,
            competitors: vec![competitor.to_owned()],
            scenarios: vec![scenario.to_owned()],
            blocks: 1,
            pages,
            concurrency: 1,
            lifecycle: LifecycleKind::Cold,
            include_base_default: false,
            allow_dev_slot: true,
            allow_invalidated_artifact: true,
            network_profile: NetworkLatencyProfile::None,
            netem: false,
            seed,
            trial_timeout: Duration::from_secs(10),
            workspace_root: Some(ws),
            base_bin: None,
            peak_bin: None,
            registry_dir: None,
            lock_path: None,
            proving_ground_bin: None,
            reproduction_command: "goodfetch-bench compare".to_owned(),
            ndjson_out: None,
            redo_ledger: None,
            redo_reason: None,
            collie_ablation: None,
            json_out: None,
        }
    }

    fn test_host_identity() -> HostIdentity {
        native_backend()
            .build_identity(&IdentityContext {
                allocator: "system".to_owned(),
                build_profile: "release".to_owned(),
                pgo: PgoDisclosure::Disabled,
                symbol_ordering: OptimizationFlag::Disabled,
                pinned_versions: BTreeMap::new(),
                execution_class: ExecutionClass::DevIsolated,
                core_assignment: None,
                page_cache_mode: PageCacheMode::Unchanged,
                network_shaper_mode: NetworkShaperMode::None,
                reproduction_command: "goodfetch-bench compare".to_owned(),
            })
            .expect("build identity")
    }

    #[test]
    fn build_trial_record_refuses_ok_false_adapter_after_http_200() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let req = test_compare_request(ws, "foxhound", "raw", 5, 42);
        let host = test_host_identity();
        let spec = AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: "http://realistic.localhost:8080/sites/5/1".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 5,
            concurrency: 4,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: false,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra: BTreeMap::new(),
        };
        let exec = AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.5,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: false,
                error: Some("partial crawl failure".to_owned()),
                pages_fetched: 0,
                items: Vec::new(),
                browser_launched: false,
                elapsed_ms: 500.0,
                collie_actions: None,
            }),
            diagnostic: None,
        };
        let obs = serde_json::json!({
            "requests": (1..=5).map(|i| serde_json::json!({
                "host": "realistic.localhost", "target": format!("/sites/5/{i}"), "status": 200
            })).collect::<Vec<_>>()
        });

        let rec = build_trial_record(
            &req,
            "abc123",
            &host,
            &comp,
            "foxhound",
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-0",
            &spec,
            &exec,
            Some(&obs),
            None,
            None,
        );
        assert_eq!(rec.verified_results, 0);
        assert!(!rec.same_work_ok);
        assert!(!rec.oracle_ok);
        assert_eq!(rec.failed_reason.as_deref(), Some("partial crawl failure"));
    }

    #[test]
    fn build_trial_record_enforces_provenance_unguarded_mark_on_collie_guard_off() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("collie"), &ws)
            .expect("load collie");
        let req = test_compare_request(ws, "collie", "collie", 1, 2440);
        let host = test_host_identity();
        let mut extra = BTreeMap::new();
        extra.insert("guard_mode".to_owned(), serde_json::json!("guard-off"));
        extra.insert("force".to_owned(), serde_json::json!(true));
        let spec = AdapterTrialSpec {
            scenario: collie::COLLIE_SCENARIO_NAME.to_owned(),
            seed_url: "http://1.actionability.test:8080/".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 2,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra,
        };

        let make_exec = |provenance_unguarded_actions: Option<u64>| AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.2,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: 2,
                items: Vec::new(),
                browser_launched: true,
                elapsed_ms: 200.0,
                collie_actions: Some(collie::CollieActionSummary {
                    guard_mode: collie::CollieGuardMode::GuardOff,
                    force: true,
                    actions_attempted: 2,
                    actions_succeeded: 2,
                    actionability_pages_ran: 2,
                    actionability_pages_right: 1,
                    actionability_results: Vec::new(),
                    provenance_unguarded_actions,
                    provenance_forced_missing_unguarded: 0,
                    cdp_commands: Some(10),
                }),
            }),
            diagnostic: None,
        };

        // Missing Provenance unguarded marks -> same_work_ok MUST be false!
        let missing = build_trial_record(
            &req,
            "abc123",
            &host,
            &comp,
            collie::COLLIE_GUARD_OFF_ARM,
            collie::COLLIE_SCENARIO_NAME,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-missing",
            &spec,
            &make_exec(Some(1)),
            None,
            None,
            None,
        );
        assert!(!missing.same_work_ok);
        assert!(
            missing
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("unguarded")),
            "expected Provenance unguarded reason, got {:?}",
            missing.failed_reason
        );

        // All completed Guard-off actions marked unguarded in Provenance -> same_work_ok true!
        let valid = build_trial_record(
            &req,
            "abc123",
            &host,
            &comp,
            collie::COLLIE_GUARD_OFF_ARM,
            collie::COLLIE_SCENARIO_NAME,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-valid",
            &spec,
            &make_exec(Some(2)),
            None,
            None,
            None,
        );
        assert!(valid.same_work_ok);
        assert!(valid.oracle_ok);
        assert_eq!(valid.verified_results, 1);
    }

    #[test]
    fn compare_request_rejects_redo_without_typed_reason() {
        let mut req = test_compare_request(default_workspace_root(), "spider", "raw", 10, 1);
        req.redo_ledger = Some(PathBuf::from("nonexistent-ledger.ndjson"));
        req.redo_reason = None;
        let backend = native_backend();
        let err = run_competitive_campaign_with_backend(&req, backend.as_ref())
            .expect_err("--redo without --redo-reason must fail closed");
        assert!(
            err.to_string().contains("--redo-reason"),
            "unexpected error: {err}"
        );
    }

    fn make_passing_warm_trial(
        req: &CompareRequest,
        host: &HostIdentity,
        comp: &LoadedCompetitor,
        spec: &AdapterTrialSpec,
        attempt_id: &str,
    ) -> Layer3TrialRecord {
        let exec = AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.2,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: 5,
                items: Vec::new(),
                browser_launched: false,
                elapsed_ms: 200.0,
                collie_actions: None,
            }),
            diagnostic: None,
        };
        let mut rec = build_trial_record(
            req,
            "abc123",
            host,
            comp,
            &comp.manifest.name,
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            attempt_id,
            spec,
            &exec,
            None,
            None,
            None,
        );
        rec.verified_results = 5;
        rec.same_work_ok = true;
        rec.oracle_ok = true;
        rec
    }

    #[test]
    fn propagate_warm_close_orphans_fails_cell_and_preserves_other_products() {
        let ws = default_workspace_root();
        let foxhound = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let spider = load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws)
            .expect("load spider");
        let req = test_compare_request(ws, "foxhound", "raw", 5, 42);
        let host = test_host_identity();
        let spec = AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: "http://realistic.localhost:8080/sites/5/1".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 5,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: false,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra: BTreeMap::new(),
        };

        let mut records = vec![
            make_passing_warm_trial(&req, &host, &foxhound, &spec, "fx-b0"),
            make_passing_warm_trial(&req, &host, &spider, &spec, "sp-b0"),
        ];
        assert!(!records[0].is_failed_or_disqualified());
        assert!(!records[1].is_failed_or_disqualified());

        propagate_warm_close_orphans(&mut records, "foxhound", 2);

        assert_eq!(records[0].surviving_children, 2);
        assert!(records[0].is_failed_or_disqualified());
        assert!(
            records[0]
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("2 surviving child")),
            "expected surviving child diagnostic, got {:?}",
            records[0].failed_reason
        );
        assert_eq!(records[1].surviving_children, 0);
        assert!(!records[1].is_failed_or_disqualified());

        let views = build_views(&records, &ComputeRateCard::default_public()).expect("views");
        let fx_view = views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("foxhound view");
        let sp_view = views
            .iter()
            .find(|v| v.arm == "spider")
            .expect("spider view");
        assert_eq!(fx_view.blocks_completed, 0);
        assert!((fx_view.completion_rate - 0.0).abs() < 1e-12);
        assert_eq!(sp_view.blocks_completed, 1);
        assert!((sp_view.completion_rate - 1.0).abs() < 1e-12);
    }
}
