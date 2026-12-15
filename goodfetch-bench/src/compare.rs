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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use goodfetch_test_support::ReceivedRequests;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapter::{
    AdapterTrialExecution, AdapterTrialSpec, WarmAdapterSession, build_competitor, run_cold_trial,
};
use crate::backend::HostBackend;
use crate::chrome::{
    CanonicalChrome, inject_canonical_chrome_env, inject_expected_chrome_version_spec,
    scenario_requires_canonical_chrome,
};
use crate::competitor::{
    CompetitorTier, CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor,
    default_registry_dir, default_workspace_root, discover_competitors,
};
use crate::container_pod::{
    BENCH_POD_RUN_ENV, BENCH_POD_RUN_LABEL, ContainerRunLabelGuard, validate_container_pod_evidence,
};
use crate::gate::{
    GateDecision, GateRequest, QuietThresholds, evaluate_block_start_with_topology,
    evaluate_mid_block_breach,
};
use crate::identity::HostIdentity;
use crate::network::resolve_and_validate_wan_shaping;
use crate::pgo::disclose_profile_pgo;
use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
use crate::schema::MicroError;
use crate::session::{
    HostSessionParams, discover_host_topology, format_utc_now, native_backend, open_host_session,
    resolve_git_head_sha, write_pretty_json,
};
use crate::stats::{
    ClaimsManifest, PairedStatsConfig, PreRegisteredClaim, PrimaryMetric, StandingComparison,
    compare_campaign_arms,
};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    PlannedBlockJoinKey, RedoInvalidationReason, apply_interleaved_redo, parse_ndjson,
    serialize_ndjson,
};
use crate::types::{
    CoreAssignment, ExecutionClass, HostError, HostFailureStatus, HostProbe, Metric, MissingReason,
    NetworkLatencyProfile, NetworkShaperMode, PageCacheMode, RunTermination, WorkloadKind,
};
use crate::validate::{
    apply_crawl_robots_policy, build_smoke_spec_with_w8_options, matches_scenario_host,
    matches_scenario_host_name,
};
use crate::views::{CellThreePlusOneViews, ComputeRateCard, build_views};

/// Schema version stamped on every Layer 3 unified competitive report.
pub const COMPETITIVE_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.layer3.report.v1";

/// Default Layer 3 Proving ground seed (strictly disjoint from Layer 1 and held-out PGO).
pub const DEFAULT_COMPARE_SEED: u64 = 4144;

/// Default number of pre-Block-0 warmup iterations executed and discarded per
/// warm arm before Block 0 to eliminate cold-start leakage (#4693).
pub const DEFAULT_COMPARE_WARMUP_ITERATIONS: u32 = 1;

/// Default path of the unified `goodfetch-bench compare` JSON report, aligned
/// with `xtask targets report` (`xtask/src/targets.rs`) and `just targets` (#4446).
pub const DEFAULT_COMPARE_REPORT: &str = "target/bench/compare-report.json";

/// Page-count threshold at which timed `compare` campaigns enable lock-free
/// Proving ground `--benchmark-observations` mode (#4690). Validation
/// (`validate.rs`) never enables this flag.
pub const HIGH_RPS_BENCHMARK_OBSERVATIONS_PAGE_THRESHOLD: u64 = 1_000;

/// Default Layer 3 scenarios scheduled when [`CompareRequest::scenarios`] is empty,
/// aligned with Baseline 0 requirements (`foxhound -> raw`, `collie -> browser`,
/// plus `"polite"` and `"extraction"`).
pub const DEFAULT_COMPARE_SCENARIOS: [&str; 4] = ["raw", "polite", "extraction", "browser"];

/// Resolves the effective Layer 3 scenario list for a comparison run, falling back
/// to [`DEFAULT_COMPARE_SCENARIOS`] whenever `requested` is empty.
#[must_use]
pub fn resolve_compare_scenarios(requested: &[String]) -> Vec<String> {
    if requested.is_empty() {
        DEFAULT_COMPARE_SCENARIOS
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        requested.to_vec()
    }
}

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
    /// Lowercase `sha256:<64-hex>` content digest of the executable file (`#4790`).
    #[serde(default)]
    pub sha256: String,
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
    let canonical_bin = std::fs::canonicalize(bin).map_err(|err| {
        MicroError::InvalidArgument(format!(
            "failed to canonicalize `{}` shipped binary `{}`: {err}",
            axis.label(),
            bin.display()
        ))
    })?;
    let build_info = probe_shipped_binary_build_info(&canonical_bin)?;
    if publishable {
        if build_info.tree_dirty {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses dirty `{}` shipped binary `{}` (`tree_dirty == true`)",
                axis.label(),
                canonical_bin.display()
            )));
        }
        let head = expected_head.trim();
        if head.is_empty() || head == "unknown" || build_info.commit_sha != head {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses `{}` shipped binary `{}`: commit_sha `{}` != HEAD `{head}`",
                axis.label(),
                canonical_bin.display(),
                build_info.commit_sha
            )));
        }
        if build_info.profile.eq_ignore_ascii_case("debug")
            || build_info.profile.eq_ignore_ascii_case("dev")
        {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses `{}` shipped binary `{}` built with non-release profile `{}`",
                axis.label(),
                canonical_bin.display(),
                build_info.profile
            )));
        }
        if build_info.target_triple != crate::types::SHIPPED_LINUX_MUSL_TARGET {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses `{}` shipped binary `{}` built for wrong target `{}` (required shipped Linux musl target `{}`)",
                axis.label(),
                canonical_bin.display(),
                build_info.target_triple,
                crate::types::SHIPPED_LINUX_MUSL_TARGET
            )));
        }
        match axis {
            CompileAxis::Base => {
                if build_info.pgo_corpus_sha256.is_some() {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `base` shipped binary `{}` with PGO enabled (`pgo_corpus_sha256` present)",
                        canonical_bin.display()
                    )));
                }
                if build_info.symbol_ordering {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `base` shipped binary `{}` with `symbol_ordering == true`",
                        canonical_bin.display()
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
                        canonical_bin.display()
                    )));
                }
                if !build_info.allocator.eq_ignore_ascii_case("mimalloc") {
                    return Err(MicroError::InvalidArgument(format!(
                        "publishable compare refuses `peak` shipped binary `{}` using allocator `{}` (expected `mimalloc`)",
                        canonical_bin.display(),
                        build_info.allocator
                    )));
                }
            }
        }
    }
    let binary_bytes = std::fs::read(&canonical_bin).map_err(|err| {
        MicroError::InvalidArgument(format!(
            "failed to read `{}` shipped binary `{}` for SHA-256 digest: {err}",
            axis.label(),
            canonical_bin.display()
        ))
    })?;
    let sha256 = format!("sha256:{:x}", Sha256::digest(&binary_bytes));
    Ok(VerifiedShippedBinary {
        axis,
        path: canonical_bin,
        sha256,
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
    if publishable
        && let (Some(base_v), Some(peak_v)) = (&base, &peak)
        && (base_v.path == peak_v.path
            || (!base_v.sha256.is_empty() && base_v.sha256 == peak_v.sha256))
    {
        return Err(MicroError::InvalidArgument(format!(
            "publishable compare refuses undeclared binary reuse: `--base-bin` (`{}`, {}) and `--peak-bin` (`{}`, {}) share the same executable or content digest",
            base_v.path.display(),
            base_v.sha256,
            peak_v.path.display(),
            peak_v.sha256
        )));
    }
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

/// Explicit named cell binding [`TargetsSummary`] throughput, peak memory,
/// `site_pages`, and `concurrency` to one measured cell (#4449).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetsCell {
    /// Scenario / family name (for example `"raw"`).
    pub family: String,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub network_profile: NetworkLatencyProfile,
    /// Site page count measured in this cell.
    pub site_pages: u64,
    /// Worker concurrency measured in this cell.
    pub concurrency: u32,
}

impl Default for TargetsCell {
    fn default() -> Self {
        Self {
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            network_profile: NetworkLatencyProfile::None,
            site_pages: 0,
            concurrency: 0,
        }
    }
}

/// One Spider size-cell measurement binding `site_pages`, `concurrency`, and
/// tagged peak resident memory to a single measured cell (#4449).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetsSizePoint {
    /// Site page count measured at this point.
    pub site_pages: u64,
    /// Worker concurrency measured at this point.
    pub concurrency: u32,
    /// Tagged Spider peak resident memory in bytes (`memory.peak`).
    pub spider_peak_memory_bytes: Metric<u64>,
}

/// Summary figures consumed by `xtask::targets` (ADR 0134, #4449).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetsSummary {
    /// Explicit named cell to which all throughput and peak-memory figures are bound.
    pub cell: TargetsCell,
    /// Foxhound verified pages/sec measured in `cell`.
    pub foxhound_pages_per_sec: Metric<f64>,
    /// Spider verified pages/sec measured in `cell`.
    pub spider_pages_per_sec: Metric<f64>,
    /// Spider peak resident memory in bytes (`memory.peak`) measured in `cell`.
    pub spider_peak_memory_bytes: Metric<u64>,
    /// Foxhound peak resident memory in bytes (`memory.peak`) measured in `cell`.
    pub foxhound_peak_memory_bytes: Metric<u64>,
    /// Spider peak resident memory points with explicit `(site_pages, concurrency)` binding.
    pub spider_size_points: Vec<TargetsSizePoint>,
}

impl Default for TargetsSummary {
    fn default() -> Self {
        Self {
            cell: TargetsCell::default(),
            foxhound_pages_per_sec: Metric::Missing(MissingReason::NoSamplesCollected {}),
            spider_pages_per_sec: Metric::Missing(MissingReason::NoSamplesCollected {}),
            spider_peak_memory_bytes: Metric::Missing(MissingReason::NoSamplesCollected {}),
            foxhound_peak_memory_bytes: Metric::Missing(MissingReason::NoSamplesCollected {}),
            spider_size_points: Vec::new(),
        }
    }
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
    /// Optional competitor slugs excluded after tier/explicit filtering (used by
    /// split Foxhound/Collie `baseline-0` Layer 3 invocations, `#4179`).
    pub exclude_competitors: Vec<String>,
    /// Scenarios to run (default: [`DEFAULT_COMPARE_SCENARIOS`]).
    pub scenarios: Vec<String>,
    /// Number of interleaved paired blocks `B` (default: `5`).
    pub blocks: u32,
    /// Number of pre-Block-0 warmup iterations executed and discarded per warm
    /// arm before Block 0 (`0` disables warmup; ignored on `cold` lifecycle; `#4693`).
    pub warmup_iterations: u32,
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
    /// Reserved quiet-share core indices for `dev-isolated` runs.
    pub quiet_cores: Vec<u32>,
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
    /// Optional Proving ground Rung 2 online-challenge configuration file
    /// (`--copy online --online-config <path>`, `#4675`).
    pub online_config: Option<PathBuf>,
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

/// Unsupported rival recorded transparently in [`CompetitiveReport`] with its
/// capability-gap reason and strictly NO comparative speedup ratio or Standing (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedRivalRecord {
    /// Rival identifier from `competitor.toml`.
    pub rival: String,
    /// Human-readable rival display name.
    pub display_name: String,
    /// Scenario / family name (e.g. `"rendered"`).
    pub family: String,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Explicit capability-gap reason from `competitor.toml` or profile availability.
    pub reason: String,
}

/// Complete Layer 3 unified competitive report JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Predeclared claims and planned-block manifest built prior to trial execution (`#4787`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims_manifest: Option<ClaimsManifest>,
    /// Unsupported rivals recorded with capability-gap reasons and zero ratios (`#4778`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported_rivals: Vec<UnsupportedRivalRecord>,
    /// Whether host isolation and calm conditions allow this campaign to settle
    /// default browser/identity configurations (`#4778`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults_settlement: Option<crate::witness::rendered::DefaultsSettlementVerdict>,
    /// Optional 2-point marginal Callgrind slopes (`A8`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marginal_callgrind: Vec<MarginalCallgrindSlope>,
    /// Summary bars consumed by `xtask::targets`.
    pub targets_summary: TargetsSummary,
    /// Collie Guard-on vs Guard-off scenario report, Guard gap, actionability
    /// probe counts, Collie price table, and non-blocking targets (`#2440`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collie_scenario: Option<collie::CollieScenarioReport>,
    /// Optional descriptive Proving ground site-ledger observations (`#2439`, `#4883`),
    /// kept strictly separate from measured targets, reference timing, and Standings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_ledger: Option<crate::witness::site_ledger::SiteLedgerReport>,
    /// Count of raw trial records (including archived `--redo` history).
    pub total_trial_records: usize,
    /// Configured pre-Block-0 warmup iterations per warm arm (#4693).
    pub warmup_iterations_configured: u32,
    /// Total pre-Block-0 warmup iterations executed and discarded before Block 0 (#4693).
    pub warmup_iterations_discarded: u64,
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

    /// Renders the descriptive Proving ground site-ledger Markdown report when
    /// attached (`#2439`, `#4883`).
    #[must_use]
    pub fn format_site_ledger_markdown(&self) -> Option<String> {
        self.site_ledger
            .as_ref()
            .map(crate::witness::site_ledger::SiteLedgerReport::format_markdown)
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
    let registry_dir = req
        .registry_dir
        .clone()
        .unwrap_or_else(|| default_registry_dir(&workspace_root));

    let discovered = discover_competitors(&registry_dir, &workspace_root)
        .map_err(|err| MicroError::InvalidArgument(format!("discovering competitors: {err}")))?;
    let selected = filter_competitors(
        discovered,
        req.tier,
        &req.competitors,
        &req.exclude_competitors,
    )?;
    if selected.is_empty() {
        return Err(MicroError::InvalidArgument(
            "no competitors matched the requested tier/filter".to_owned(),
        ));
    }

    let axes = selected_axis_pairs(req.include_base_default);
    let scenarios = resolve_compare_scenarios(&req.scenarios);
    if req.base_bin.is_some() || req.peak_bin.is_some() {
        let product_eligible = |product: &str| {
            selected
                .iter()
                .filter(|comp| comp.manifest.name == product)
                .any(|comp| {
                    axes.iter().any(|&(compile, guarantee)| {
                        comp.manifest.profiles.get(compile, guarantee).is_some()
                            && scenarios.iter().any(|scenario| {
                                comp.manifest
                                    .scenarios
                                    .get(scenario.as_str())
                                    .is_some_and(|cap| cap.supported)
                            })
                    })
                })
        };
        if product_eligible("foxhound") && product_eligible("collie") {
            return Err(MicroError::InvalidArgument(
                "`--base-bin`/`--peak-bin` specify a single product binary and cannot be combined with a run where both `foxhound` and `collie` are eligible across the selected axes and scenarios (run `foxhound` and `collie` separately)".to_owned(),
            ));
        }
    }
    let (network_shaper, net_caps) = resolve_and_validate_wan_shaping(
        execution_class,
        req.network_profile,
        req.netem,
        &backend.capabilities(),
    )?;
    let shipped_binaries = verify_requested_shipped_binaries(
        req.base_bin.as_deref(),
        req.peak_bin.as_deref(),
        &commit_sha,
        execution_class.publishable(),
    )?;
    if execution_class.publishable() {
        let first_party_needs_axis = |axis: CompileAxis| {
            selected.iter().any(|comp| {
                matches!(comp.manifest.name.as_str(), "foxhound" | "collie")
                    && axes.iter().any(|&(compile, guarantee)| {
                        compile == axis
                            && comp.manifest.profiles.get(compile, guarantee).is_some()
                            && scenarios.iter().any(|scenario| {
                                comp.manifest
                                    .scenarios
                                    .get(scenario.as_str())
                                    .is_some_and(|cap| cap.supported)
                            })
                    })
            })
        };
        if first_party_needs_axis(CompileAxis::Base) && shipped_binaries.base.is_none() {
            return Err(MicroError::InvalidArgument(
                "publishable compare refuses linked fallback for first-party `base` axis: supply a verified shipped Linux musl executable via `--base-bin` (or opt into `--allow-dev-slot` for exploratory evidence)".to_owned(),
            ));
        }
        if first_party_needs_axis(CompileAxis::Peak) && shipped_binaries.peak.is_none() {
            return Err(MicroError::InvalidArgument(
                "publishable compare refuses linked fallback for first-party `peak` axis: supply a verified shipped Linux musl executable via `--peak-bin` (or opt into `--allow-dev-slot` for exploratory evidence)".to_owned(),
            ));
        }
    }
    let needs_canonical_chrome = axes.iter().any(|&(compile, guarantee)| {
        scenarios.iter().any(|scenario| {
            selected.iter().any(|comp| {
                comp.manifest.profiles.get(compile, guarantee).is_some()
                    && comp
                        .manifest
                        .scenarios
                        .get(scenario.as_str())
                        .is_some_and(|cap| {
                            cap.supported
                                && (scenario_requires_canonical_chrome(scenario)
                                    || (scenario == "extraction" && comp.manifest.name == "collie"))
                        })
            })
        })
    });
    let canonical_chrome: Option<CanonicalChrome> = if needs_canonical_chrome {
        let resolved =
            backend
                .resolve_canonical_chrome()
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: "compare".to_owned(),
                    detail,
                })?;
        let build_req = crate::witness::rendered::RenderedBuildRequirement {
            build_name: "canonical-chrome".to_owned(),
            resolved_executable: Some(resolved.executable.clone()),
            required_version: crate::chrome::ambient_expected_chrome_version(),
            probed_version: Some(resolved.version_string.clone()),
        };
        crate::witness::rendered::verify_required_rendered_build(&build_req).map_err(|detail| {
            MicroError::WorkerFailed {
                brick: "compare".to_owned(),
                detail,
            }
        })?;
        Some(resolved)
    } else {
        None
    };

    let mut built_variants: BTreeSet<(String, String, Vec<String>)> = BTreeSet::new();
    for comp in &selected {
        for &(compile, guarantee) in &axes {
            let has_base_for_guarantee = axes.contains(&(CompileAxis::Base, guarantee));
            for profile in resolve_cell_profiles_for_competitor(
                &comp.manifest,
                compile,
                guarantee,
                has_base_for_guarantee,
            ) {
                disclose_profile_pgo(compile, &profile).map_err(|errs| {
                    MicroError::InvalidArgument(format!(
                        "PGO fairness check failed for `{}` ({}-{}-{}): {}",
                        comp.manifest.name,
                        compile.label(),
                        guarantee.label(),
                        profile.allocator,
                        errs.join("; ")
                    ))
                })?;
                let build_key = (
                    comp.manifest.name.clone(),
                    profile.allocator.clone(),
                    profile.build_args.clone(),
                );
                if built_variants.insert(build_key) {
                    build_competitor(comp, &profile, Duration::from_secs(180)).map_err(|err| {
                        MicroError::WorkerFailed {
                            brick: comp.manifest.name.clone(),
                            detail: err.to_string(),
                        }
                    })?;
                }
            }
        }
    }

    let session = open_host_session(
        &HostSessionParams {
            lock_label: "compare",
            execution_class,
            allow_invalidated_artifact: req.allow_invalidated_artifact,
            requires_timed_gate: true,
            lock_already_held,
            page_cache: PageCacheMode::Unchanged,
            network_shaper,
            quiet_cores: &req.quiet_cores,
            lock_path: req.lock_path.as_deref(),
            build_profile: "auto",
            reproduction_command: &req.reproduction_command,
        },
        backend,
    )?;

    let mut host_identity = session.host_identity;
    let session_core_assignment = session.core_assignment.clone();
    let session_tool_cores: Vec<u32> = session_core_assignment
        .as_ref()
        .map_or_else(Vec::new, |c| c.tool_cores.clone());
    let host_topology = discover_host_topology();
    let caps = backend.capabilities();
    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let block_gate_req = GateRequest {
        execution_class,
        workload_kind: WorkloadKind::TimedWall,
        page_cache: PageCacheMode::Unchanged,
        network_shaper,
        logical_cpus,
        reserved_quiet_cores: req.quiet_cores.clone(),
        allow_invalidated_artifact: req.allow_invalidated_artifact,
    };
    let mut block_thresholds = QuietThresholds::default();
    if execution_class == ExecutionClass::DevIsolated {
        block_thresholds.max_wait_seconds = 0;
    }

    let pg_options = ProvingGroundLaunchOptions {
        network_profile: req.network_profile,
        shaper_mode: network_shaper,
        workers: session_core_assignment
            .as_ref()
            .and_then(CoreAssignment::proving_ground_workers),
        benchmark_observations: req.pages >= HIGH_RPS_BENCHMARK_OBSERVATIONS_PAGE_THRESHOLD,
        pinned_cores: session_core_assignment
            .as_ref()
            .map_or_else(Vec::new, |c| c.proving_ground_cores.clone()),
        online_config: req.online_config.clone(),
    };
    let pg = ProvingGroundHandle::start_for_execution_class_with_options(
        req.seed,
        req.proving_ground_bin.as_deref(),
        execution_class,
        &pg_options,
        None,
        &net_caps,
    )?;
    let uses_veth_ifb = pg.network_link().is_some_and(|link| {
        link.topology.is_some() && link.shaper_mode == NetworkShaperMode::KernelTcNetem
    });
    let network_invalidation = if uses_veth_ifb {
        None
    } else {
        evaluate_network_shaper_invalidation(
            req.network_profile,
            network_shaper,
            pg.serve_line().map(|line| &line.network),
        )
    };
    if let Some(reason) = &network_invalidation {
        if !req.allow_invalidated_artifact {
            return Err(MicroError::Host(HostError::InvalidatedNetwork {
                reasons: vec![reason.clone()],
            }));
        }
        host_identity
            .soft
            .transient_notes
            .insert("network_shaper_invalidation".to_owned(), reason.clone());
    }
    shipped_binaries.record_into_host(&mut host_identity)?;
    let mut new_records = Vec::new();
    let mut planned_claims: Vec<PreRegisteredClaim> = Vec::new();
    let mut planned_blocks: Vec<PlannedBlockJoinKey> = Vec::new();
    let mut warmup_iterations_discarded: u64 = 0;
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&req.seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);
    let mut session_invalidation =
        if !session.host_warnings.is_empty() && !host_identity.is_publishable() {
            InvalidationState::InvalidatedHost {
                reason: session.host_warnings.join("; "),
            }
        } else {
            InvalidationState::Valid
        };
    if let Some(reason) = &network_invalidation {
        session_invalidation =
            session_invalidation.combine(&InvalidationState::InvalidatedNetwork {
                reason: reason.clone(),
            });
    }
    let mut any_invalidation = !session_invalidation.is_valid();
    let unsupported_rivals = collect_unsupported_rivals(&selected, &axes, &scenarios);
    let mut last_host_probe: Option<HostProbe> = None;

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
            let scenario_uses_chrome = |comp: &LoadedCompetitor| -> bool {
                if comp.manifest.container.is_some() {
                    return false;
                }
                scenario_requires_canonical_chrome(scenario)
                    || (scenario == "extraction" && comp.manifest.name == "collie")
                    || (scenario == "handled"
                        && comp.manifest.name == "foxhound"
                        && guarantee == GuaranteeAxis::Default)
            };
            let has_base_for_guarantee = axes.contains(&(CompileAxis::Base, guarantee));
            // Maintain one persistent warm session per eligible (competitor, allocator)
            // variant across all blocks of this (axis, scenario) cell so warm trials reuse
            // the process instead of restarting on every trial (F5, #4790).
            // Declare container run-label guards BEFORE warm_sessions so Rust's
            // reverse drop order closes adapter processes first and then
            // force-removes any surviving containers/pods on early `?` or panic.
            let mut warm_container_labels: BTreeMap<String, (String, ContainerRunLabelGuard)> =
                BTreeMap::new();
            let mut warm_sessions: BTreeMap<String, WarmAdapterSession> = BTreeMap::new();
            let mut warm_start_errors: BTreeMap<String, String> = BTreeMap::new();
            if req.lifecycle == LifecycleKind::Warm {
                for comp in &eligible {
                    if !comp.manifest.lifecycles.contains(&LifecycleKind::Warm) {
                        continue;
                    }
                    for profile in resolve_cell_profiles_for_competitor(
                        &comp.manifest,
                        compile,
                        guarantee,
                        has_base_for_guarantee,
                    ) {
                        let session_key = warm_session_key(&comp.manifest.name, &profile.allocator);
                        let mut effective_profile = profile;
                        if scenario_uses_chrome(comp)
                            && let Some(chrome) = &canonical_chrome
                        {
                            inject_canonical_chrome_env(&mut effective_profile.env, chrome);
                        }
                        let container_scope = format!(
                            "warm-{scenario}-{}-{}-{}",
                            compile.label(),
                            guarantee.label(),
                            effective_profile.allocator
                        );
                        if let Some(run_label) = inject_compare_container_run_label(
                            comp,
                            &mut effective_profile,
                            pg.address().port(),
                            &container_scope,
                        ) {
                            warm_container_labels.insert(
                                session_key.clone(),
                                (
                                    comp.manifest.name.clone(),
                                    ContainerRunLabelGuard::new(run_label),
                                ),
                            );
                        }
                        let warm_startup_timeout = if comp.manifest.container.is_some() {
                            Duration::from_secs(120)
                        } else {
                            Duration::from_secs(30)
                        };
                        match WarmAdapterSession::start_with_class(
                            backend,
                            comp,
                            &effective_profile,
                            &session_tool_cores,
                            PageCacheMode::Unchanged,
                            warm_startup_timeout,
                            execution_class,
                        ) {
                            Ok(warm) => {
                                warm_sessions.insert(session_key, warm);
                            }
                            Err(err) => {
                                warm_start_errors.insert(session_key, err.to_string());
                            }
                        }
                    }
                }
            }

            let extraction_answers = if scenario == "extraction" || scenario == "handled" {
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
                crate::competitor::ProfileMapping,
            )> = Vec::new();
            for comp in &eligible {
                let profiles = resolve_cell_profiles_for_competitor(
                    &comp.manifest,
                    compile,
                    guarantee,
                    has_base_for_guarantee,
                );
                for profile in profiles {
                    if scenario == collie::COLLIE_SCENARIO_NAME {
                        for (arm, mode) in
                            collie::expand_collie_competitor_rows(&comp.manifest.name)
                        {
                            scheduled_rows.push((comp, arm, Some(mode), profile.clone()));
                        }
                    } else if crate::antibot_w8::is_w8_scenario(scenario) {
                        for arm in crate::antibot_w8::expand_w8_competitor_rows(
                            &comp.manifest.name,
                            &req.competitors,
                        ) {
                            scheduled_rows.push((comp, arm, None, profile.clone()));
                        }
                    } else {
                        scheduled_rows.push((comp, comp.manifest.name.clone(), None, profile));
                    }
                }
            }

            // Record predeclared claims and planned-block join keys BEFORE executing blocks (#4787).
            if !crate::types::is_descriptive_site_ledger_family(scenario) {
                let effective_pages = req.pages.max(1);
                let effective_concurrency = req.concurrency.max(1);
                let cell_digest = compute_workload_digest(
                    scenario,
                    effective_pages,
                    effective_concurrency,
                    req.network_profile,
                    req.lifecycle,
                    guarantee,
                );
                let cand_rows: Vec<_> = scheduled_rows
                    .iter()
                    .filter(|(_, arm, _, _)| crate::types::is_first_party_arm_name(arm))
                    .collect();
                let rival_rows: Vec<_> = scheduled_rows
                    .iter()
                    .filter(|(_, arm, _, _)| !crate::types::is_first_party_arm_name(arm))
                    .collect();
                if !cand_rows.is_empty() && !rival_rows.is_empty() {
                    for (_, cand_arm, _, cand_profile) in &cand_rows {
                        let cand_alloc = Some(cand_profile.allocator.clone());
                        for (rival_comp, rival_arm, _, rival_profile) in &rival_rows {
                            let rival_alloc = Some(rival_profile.allocator.clone());
                            planned_claims.push(PreRegisteredClaim {
                                id: None,
                                candidate_arm: (*cand_arm).clone(),
                                rival_arm: (*rival_arm).clone(),
                                family: scenario.clone(),
                                compile_axis: compile,
                                guarantee_axis: guarantee,
                                concurrency: effective_concurrency,
                                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                                workload_size: Some(effective_pages),
                                workload_digest: Some(cell_digest.clone()),
                                lifecycle: Some(req.lifecycle),
                                host_hard_hash: Some(host_identity.host_hard_hash.clone()),
                                settings_profile: Some(guarantee.label().to_owned()),
                                candidate_allocator: cand_alloc.clone(),
                                rival_allocator: rival_alloc,
                                candidate_build: Some(commit_sha.clone()),
                                rival_build: Some(rival_comp.manifest.version.clone()),
                            });
                        }
                    }
                    for block in 0..req.blocks.max(1) {
                        planned_blocks.push(PlannedBlockJoinKey {
                            experiment: req.campaign.clone(),
                            family: Some(scenario.clone()),
                            host_hard_hash: host_identity.host_hard_hash.clone(),
                            lifecycle: req.lifecycle,
                            workload_digest: cell_digest.clone(),
                            workload_size: Some(effective_pages),
                            compile_axis: compile,
                            guarantee_axis: guarantee,
                            settings_profile: Some(guarantee.label().to_owned()),
                            concurrency: effective_concurrency,
                            block,
                            task_id: "primary".to_owned(),
                        });
                    }
                }
            }

            let cell_records_start = new_records.len();
            if req.lifecycle == LifecycleKind::Warm && req.warmup_iterations > 0 {
                for warmup_idx in 0..req.warmup_iterations {
                    for (comp, arm_name, guard_mode, profile) in &scheduled_rows {
                        if !comp.manifest.lifecycles.contains(&LifecycleKind::Warm) {
                            continue;
                        }
                        if let Err(err) = pg.reset_observations() {
                            close_warm_sessions(warm_sessions);
                            return Err(err);
                        }
                        let (spec, effective_profile) = build_compare_trial_inputs(
                            req,
                            &pg,
                            &shipped_binaries,
                            canonical_chrome.as_ref(),
                            scenario,
                            compile,
                            guarantee,
                            comp,
                            arm_name,
                            profile,
                            *guard_mode,
                            scenario_uses_chrome(comp),
                        );
                        let warmup_attempt_id = if comp.manifest.build_variants.len() > 1 {
                            format!(
                                "{arm_name}-{}-{scenario}-{}-{}-warmup{warmup_idx}",
                                effective_profile.allocator,
                                compile.label(),
                                guarantee.label()
                            )
                        } else {
                            format!(
                                "{arm_name}-{scenario}-{}-{}-warmup{warmup_idx}",
                                compile.label(),
                                guarantee.label()
                            )
                        };
                        let _discarded = execute_trial_symmetric(
                            backend,
                            comp,
                            &effective_profile,
                            req.lifecycle,
                            &session_tool_cores,
                            &mut warm_sessions,
                            &warm_start_errors,
                            &warmup_attempt_id,
                            &spec,
                        );
                        warmup_iterations_discarded = warmup_iterations_discarded.saturating_add(1);
                    }
                }
            }
            for block in 0..req.blocks.max(1) {
                let block_wait_started = Instant::now();
                let block_decision = match evaluate_block_start_with_topology(
                    &caps,
                    &block_gate_req,
                    host_topology.as_ref(),
                    &block_thresholds,
                    || probe_for_class(backend, execution_class, &req.quiet_cores),
                    sleep_seconds,
                    || block_wait_started.elapsed().as_secs(),
                ) {
                    Ok(decision) => decision,
                    Err(err) => {
                        close_warm_sessions(warm_sessions);
                        return Err(MicroError::Host(err));
                    }
                };
                let (block_cores, mut block_invalidation) = match block_decision {
                    GateDecision::Proceed {
                        core_assignment, ..
                    } => {
                        let cores = core_assignment
                            .as_ref()
                            .or(session_core_assignment.as_ref())
                            .map_or_else(Vec::new, |c| c.tool_cores.clone());
                        (cores, session_invalidation.clone())
                    }
                    GateDecision::Invalidated { reasons, .. } => {
                        any_invalidation = true;
                        host_identity =
                            host_identity.invalidated(HostFailureStatus::InvalidatedHost);
                        let inv =
                            session_invalidation.combine(&InvalidationState::InvalidatedHost {
                                reason: reasons.join("; "),
                            });
                        (session_tool_cores.clone(), inv)
                    }
                };

                let block_records_start = new_records.len();
                let mut order: Vec<usize> = (0..scheduled_rows.len()).collect();
                shuffle_indices(&mut order, &mut rng);
                let mid_checkpoint = (order.len() > 1).then_some(order.len() / 2);
                for (pos, idx) in order.iter().copied().enumerate() {
                    let (comp, ref arm_name, guard_mode, ref profile) = scheduled_rows[idx];
                    if let Err(err) = pg.reset_observations() {
                        close_warm_sessions(warm_sessions);
                        return Err(err);
                    }
                    let (spec, mut effective_profile) = build_compare_trial_inputs(
                        req,
                        &pg,
                        &shipped_binaries,
                        canonical_chrome.as_ref(),
                        scenario,
                        compile,
                        guarantee,
                        comp,
                        arm_name,
                        profile,
                        guard_mode,
                        scenario_uses_chrome(comp),
                    );
                    let attempt_id = if comp.manifest.build_variants.len() > 1 {
                        format!(
                            "{arm_name}-{}-{scenario}-{}-{}-b{block}",
                            effective_profile.allocator,
                            compile.label(),
                            guarantee.label()
                        )
                    } else {
                        format!(
                            "{arm_name}-{scenario}-{}-{}-b{block}",
                            compile.label(),
                            guarantee.label()
                        )
                    };
                    let cold_container_guard = if req.lifecycle == LifecycleKind::Cold
                        || !comp.manifest.lifecycles.contains(&LifecycleKind::Warm)
                    {
                        inject_compare_container_run_label(
                            comp,
                            &mut effective_profile,
                            pg.address().port(),
                            &attempt_id,
                        )
                        .map(ContainerRunLabelGuard::new)
                    } else {
                        None
                    };
                    let exec = execute_trial_symmetric(
                        backend,
                        comp,
                        &effective_profile,
                        req.lifecycle,
                        &block_cores,
                        &mut warm_sessions,
                        &warm_start_errors,
                        &attempt_id,
                        &spec,
                    );
                    let obs = pg.observations().ok();
                    let w8_oracle_answers =
                        crate::antibot_w8::is_w8_scenario(scenario).then(|| {
                            let exited_ok = matches!(
                                exec.termination,
                                RunTermination::Exited { code: Some(0) }
                            );
                            let (adapter_ok, items) =
                                exec.output.as_ref().map_or((false, &[][..]), |o| {
                                    (exited_ok && o.ok, o.items.as_slice())
                                });
                            crate::witness::antibot_w8::query_live_proving_ground_w8_oracle(
                                &pg, arm_name, &spec, adapter_ok, items,
                            )
                        });
                    let mut record = build_trial_record_with_allocator(
                        req,
                        &commit_sha,
                        &host_identity,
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
                        w8_oracle_answers.as_ref(),
                        &block_invalidation,
                        Some(&effective_profile.allocator),
                    );
                    if let Some(guard) = cold_container_guard {
                        verify_and_propagate_surviving_containers(
                            std::slice::from_mut(&mut record),
                            &comp.manifest.name,
                            LifecycleKind::Cold,
                            guard,
                        );
                    }
                    new_records.push(record);

                    let done_in_block = pos + 1;
                    let is_mid_or_post =
                        mid_checkpoint == Some(done_in_block) || done_in_block == order.len();
                    if is_mid_or_post {
                        let probe = match probe_mid_block_for_class(
                            backend,
                            execution_class,
                            &req.quiet_cores,
                        ) {
                            Ok(probe) => probe,
                            Err(err) => {
                                close_warm_sessions(warm_sessions);
                                return Err(MicroError::Host(err));
                            }
                        };
                        last_host_probe = Some(probe.clone());
                        if let Err(boxed) = evaluate_mid_block_breach(
                            &probe,
                            &block_gate_req,
                            &block_thresholds,
                            &host_identity,
                        ) {
                            let (invalidated_identity, host_err) = *boxed;
                            if !req.allow_invalidated_artifact {
                                close_warm_sessions(warm_sessions);
                                return Err(MicroError::Host(host_err));
                            }
                            any_invalidation = true;
                            host_identity = invalidated_identity;
                            let breach = InvalidationState::InvalidatedHost {
                                reason: host_err.to_string(),
                            };
                            block_invalidation = block_invalidation.combine(&breach);
                            for rec in &mut new_records[block_records_start..] {
                                rec.invalidation = rec.invalidation.combine(&breach);
                            }
                        }
                    } else {
                        backend.refresh_mid_block_baseline();
                    }
                }
            }

            for (session_key, warm) in warm_sessions {
                let survivors = warm.close();
                if survivors > 0 {
                    let product_name = warm_container_labels.get(&session_key).map_or_else(
                        || {
                            session_key
                                .rsplit_once("::")
                                .map_or(session_key.as_str(), |(name, _)| name)
                                .to_owned()
                        },
                        |(name, _)| name.clone(),
                    );
                    propagate_warm_close_orphans(
                        &mut new_records[cell_records_start..],
                        &product_name,
                        survivors,
                    );
                }
                if let Some((product, guard)) = warm_container_labels.remove(&session_key) {
                    verify_and_propagate_surviving_containers(
                        &mut new_records[cell_records_start..],
                        &product,
                        LifecycleKind::Warm,
                        guard,
                    );
                }
            }
            for (_session_key, (product, guard)) in warm_container_labels {
                verify_and_propagate_surviving_containers(
                    &mut new_records[cell_records_start..],
                    &product,
                    LifecycleKind::Warm,
                    guard,
                );
            }
            if invalidate_mislabeled_lifecycle_records(&mut new_records[cell_records_start..]) {
                any_invalidation = true;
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
    let mut candidate_arms: Vec<&str> = vec!["foxhound", "collie", collie::COLLIE_GUARD_OFF_ARM];
    candidate_arms.extend(crate::antibot_w8::W8_FIRST_PARTY_ARMS);
    let standings = compare_campaign_arms(&final_records, &candidate_arms, &stats_cfg);
    let targets_cell = TargetsCell {
        family: "raw".to_owned(),
        compile_axis: CompileAxis::Peak,
        guarantee_axis: GuaranteeAxis::Matched,
        network_profile: req.network_profile,
        site_pages: req.pages.max(1),
        concurrency: req.concurrency.max(1),
    };
    let targets_summary = compute_targets_summary(&views, &targets_cell);
    let collie_scenario =
        collie::build_collie_scenario_report(&final_records, collie_page_load_readings.as_ref());

    let defaults_settlement = Some(crate::witness::rendered::evaluate_defaults_settlement(
        execution_class,
        host_identity.is_publishable(),
        session_invalidation.reason(),
        last_host_probe.as_ref(),
    ));

    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        commit: commit_sha,
        campaign: req.campaign.clone(),
        execution_class,
        publishable: execution_class.publishable()
            && host_identity.is_publishable()
            && !any_invalidation,
        host: host_identity,
        axes,
        rate_card,
        views,
        standings,
        claims_manifest: (!planned_claims.is_empty()).then_some(ClaimsManifest {
            claims: planned_claims,
            planned_blocks,
        }),
        unsupported_rivals,
        defaults_settlement,
        marginal_callgrind: Vec::new(),
        targets_summary,
        collie_scenario,
        site_ledger: None,
        total_trial_records: final_records.len(),
        warmup_iterations_configured: req.warmup_iterations,
        warmup_iterations_discarded,
    };

    write_pretty_json(req.json_out.as_deref(), &report, "CompetitiveReport")?;

    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "canonical compare trial spec builder shares exact inputs between pre-Block-0 warmup and measured block execution"
)]
fn build_compare_trial_inputs(
    req: &CompareRequest,
    pg: &ProvingGroundHandle,
    shipped_binaries: &ShippedBinariesMetadata,
    canonical_chrome: Option<&CanonicalChrome>,
    scenario: &str,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
    comp: &LoadedCompetitor,
    arm_name: &str,
    profile: &crate::competitor::ProfileMapping,
    guard_mode: Option<collie::CollieGuardMode>,
    uses_chrome: bool,
) -> (AdapterTrialSpec, crate::competitor::ProfileMapping) {
    let mut spec = build_smoke_spec_with_w8_options(
        scenario,
        pg,
        req.pages.max(1),
        compile,
        guarantee,
        req.trial_timeout,
        req.online_config.is_some(),
    );
    apply_crawl_robots_policy(&mut spec, &comp.manifest.name);
    spec.concurrency = req.concurrency.max(1);
    if matches!(comp.manifest.name.as_str(), "foxhound" | "collie")
        && let Some(verified) = shipped_binaries.for_axis(compile)
    {
        spec.extra.insert(
            "shipped_bin".to_owned(),
            serde_json::Value::String(verified.path.display().to_string()),
        );
    }
    let mut effective_profile = profile.clone();
    if uses_chrome && let Some(chrome) = canonical_chrome {
        inject_canonical_chrome_env(&mut effective_profile.env, chrome);
        inject_expected_chrome_version_spec(&mut spec.extra, chrome);
    }
    if let Some(mode) = guard_mode {
        apply_collie_scenario_spec(&mut spec, mode);
    }
    if crate::antibot_w8::is_w8_scenario(scenario) {
        spec.extra.insert(
            "w8_arm".to_owned(),
            serde_json::Value::String(arm_name.to_owned()),
        );
        let dims =
            crate::antibot_w8::resolve_dimensions_from_extra(arm_name, guarantee, &spec.extra);
        if let Ok(dims_json) = serde_json::to_value(&dims) {
            spec.extra
                .insert("w8_access_dimensions".to_owned(), dims_json);
        }
    }
    (spec, effective_profile)
}

/// Evaluates the Proving ground `ServeLine.network` calibration payload against
/// the requested [`NetworkLatencyProfile`] and [`NetworkShaperMode`], returning
/// an invalidation reason when calibration is out of tolerance, time metrics
/// are unavailable, or the active profile/shaper disagrees (#4447).
#[must_use]
pub fn evaluate_network_shaper_invalidation(
    network_profile: NetworkLatencyProfile,
    shaper_mode: NetworkShaperMode,
    network_report: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(report) = network_report {
        let time_metrics = report
            .get("time_metrics")
            .and_then(serde_json::Value::as_str);
        let calibration = report.get("calibration");
        let within_tolerance = calibration
            .and_then(|c| c.get("within_tolerance"))
            .and_then(serde_json::Value::as_bool);
        if time_metrics == Some("unavailable") || within_tolerance == Some(false) {
            let profile = report
                .get("profile")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_else(|| network_profile.proving_ground_arg());
            let shaper = report
                .get("shaper")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let target_us = calibration
                .and_then(|c| c.get("round_trip_microseconds"))
                .and_then(serde_json::Value::as_u64);
            let added_us = calibration
                .and_then(|c| c.get("added_median_microseconds"))
                .and_then(serde_json::Value::as_i64);
            return Some(format!(
                "network shaper calibration out of tolerance for profile `{profile}` (shaper=`{shaper}`, time_metrics=`{}`, target_rtt_us={target_us:?}, added_median_us={added_us:?})",
                time_metrics.unwrap_or("missing")
            ));
        }
    }

    if !network_profile.is_shaped() {
        return None;
    }

    let expected_profile = network_profile.proving_ground_arg();
    let Some(report) = network_report else {
        return Some(format!(
            "shaped network profile `{expected_profile}` missing Proving ground network shaper calibration report"
        ));
    };

    let reported_profile = report
        .get("profile")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("missing");
    if reported_profile != expected_profile {
        return Some(format!(
            "network shaper profile mismatch: expected `{expected_profile}`, Proving ground reported `{reported_profile}`"
        ));
    }

    let expected_shaper = match shaper_mode {
        NetworkShaperMode::KernelTcNetem => "netem",
        NetworkShaperMode::None | NetworkShaperMode::ProvingGroundUserSpace => "proxy",
    };
    let reported_shaper = report
        .get("shaper")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("missing");
    if reported_shaper != expected_shaper {
        return Some(format!(
            "network shaper mode mismatch for `{expected_profile}`: expected `{expected_shaper}`, Proving ground reported `{reported_shaper}`"
        ));
    }

    let within_tolerance = report
        .get("calibration")
        .and_then(|c| c.get("within_tolerance"))
        .and_then(serde_json::Value::as_bool);
    let time_metrics = report
        .get("time_metrics")
        .and_then(serde_json::Value::as_str);
    if within_tolerance != Some(true) || time_metrics != Some("available") {
        return Some(format!(
            "network shaper calibration incomplete for `{expected_profile}` (within_tolerance={within_tolerance:?}, time_metrics={time_metrics:?})"
        ));
    }

    None
}

fn probe_for_class(
    backend: &dyn HostBackend,
    execution_class: ExecutionClass,
    quiet_cores: &[u32],
) -> Result<HostProbe, HostError> {
    if execution_class == ExecutionClass::DevIsolated {
        backend.probe_reserved_cores(quiet_cores)
    } else {
        backend.probe()
    }
}

fn probe_mid_block_for_class(
    backend: &dyn HostBackend,
    execution_class: ExecutionClass,
    quiet_cores: &[u32],
) -> Result<HostProbe, HostError> {
    if execution_class == ExecutionClass::DevIsolated {
        backend.probe_mid_block(quiet_cores)
    } else {
        backend.probe_mid_block(&[])
    }
}

fn sleep_seconds(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs));
}

fn close_warm_sessions(warm_sessions: BTreeMap<String, WarmAdapterSession>) {
    for (_, warm) in warm_sessions {
        let _ = warm.close();
    }
}

fn filter_competitors(
    all: Vec<LoadedCompetitor>,
    tier: CampaignTier,
    explicit: &[String],
    excluded: &[String],
) -> Result<Vec<LoadedCompetitor>, MicroError> {
    let mut normalized_excluded = Vec::with_capacity(excluded.len());
    for raw in excluded {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(MicroError::InvalidArgument(
                "exclude_competitors entry must not be empty or whitespace".to_owned(),
            ));
        }
        if !all
            .iter()
            .any(|c| trimmed.eq_ignore_ascii_case(&c.manifest.name))
        {
            let known = all
                .iter()
                .map(|c| c.manifest.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(MicroError::InvalidArgument(format!(
                "unknown competitor `{trimmed}` in exclude_competitors (discovered: {known})"
            )));
        }
        normalized_excluded.push(trimmed);
    }

    let is_excluded = |c: &LoadedCompetitor| {
        normalized_excluded
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&c.manifest.name))
    };
    if !explicit.is_empty() {
        return Ok(all
            .into_iter()
            .filter(|c| {
                !is_excluded(c)
                    && explicit.iter().any(|name| {
                        let base = crate::antibot_w8::w8_arm_base_competitor(name)
                            .unwrap_or(name.as_str());
                        base == c.manifest.name
                    })
            })
            .collect());
    }
    Ok(all
        .into_iter()
        .filter(|c| {
            !is_excluded(c)
                && match tier {
                    CampaignTier::Core => c.manifest.tier == CompetitorTier::Core,
                    CampaignTier::Full => c.manifest.tier != CompetitorTier::Scaffold,
                }
        })
        .collect())
}

/// Resolves all build/allocator profiles scheduled for `manifest` on
/// `(compile, guarantee)` (`#4790`).
///
/// Competitors without explicit `[[build_variants]]` resolve their single
/// 2-axis profile mapping. Competitors declaring `[[build_variants]]` (such as
/// Spider's `{system (Base), jemalloc (Peak), mimalloc (Peak)}`) expand every
/// variant for `compile` and, when `(CompileAxis::Base, guarantee)` is not in
/// the active matrix (such as `Peak x Default` with `include_base_default == false`),
/// include the `Base` allocator variants alongside `Peak` so the full
/// `{system, jemalloc, mimalloc}` set is collected under identical guarantees.
#[must_use]
pub fn resolve_cell_profiles_for_competitor(
    manifest: &crate::competitor::CompetitorManifest,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
    has_base_axis_for_guarantee: bool,
) -> Vec<crate::competitor::ProfileMapping> {
    let Some(base_profile) = manifest.profiles.get(compile, guarantee) else {
        return Vec::new();
    };
    if manifest.build_variants.is_empty() {
        return vec![base_profile.clone()];
    }
    let mut resolved = Vec::new();
    for variant in &manifest.build_variants {
        let include = variant.compile_axis == compile
            || (compile == CompileAxis::Peak
                && !has_base_axis_for_guarantee
                && variant.compile_axis == CompileAxis::Base);
        if !include {
            continue;
        }
        let mut prof = base_profile.clone();
        prof.allocator.clone_from(&variant.allocator);
        prof.row_class = variant.row_class;
        prof.build_args.clone_from(&variant.build_args);
        if let Some(notes) = &variant.notes {
            prof.notes = Some(notes.clone());
        }
        resolved.push(prof);
    }
    if resolved.is_empty() {
        resolved.push(base_profile.clone());
    }
    resolved
}

fn warm_session_key(comp_name: &str, allocator: &str) -> String {
    format!("{comp_name}:{allocator}")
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
    pinned_cores: &[u32],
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
        LifecycleKind::Cold => run_cold_trial(
            backend,
            comp,
            profile,
            spec,
            PageCacheMode::Unchanged,
            pinned_cores,
        )
        .unwrap_or_else(|err| failed_exec(lifecycle, err.to_string())),
        LifecycleKind::Warm => {
            let key = warm_session_key(&comp.manifest.name, &profile.allocator);
            if let Some(session) = warm_sessions.get_mut(&key) {
                session
                    .run_trial(backend, attempt_id, spec)
                    .unwrap_or_else(|err| failed_exec(lifecycle, err.to_string()))
            } else {
                let err = warm_start_errors
                    .get(&key)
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

/// Records every selected competitor that cannot run a `(compile, guarantee, scenario)`
/// cell with its capability-gap reason and zero comparative ratio (`#4778`).
#[must_use]
pub fn collect_unsupported_rivals(
    selected: &[LoadedCompetitor],
    axes: &[(CompileAxis, GuaranteeAxis)],
    scenarios: &[String],
) -> Vec<UnsupportedRivalRecord> {
    let mut unsupported = Vec::new();
    for &(compile, guarantee) in axes {
        for scenario in scenarios {
            for comp in selected {
                let cap = comp.manifest.scenarios.get(scenario.as_str());
                let scenario_supported = cap.is_some_and(|c| c.supported);
                let has_profile = comp.manifest.profiles.get(compile, guarantee).is_some();
                if scenario_supported && has_profile {
                    continue;
                }
                let reason = if scenario_supported {
                    format!(
                        "profile `{}-{}` is not configured for `{}`",
                        compile.label(),
                        guarantee.label(),
                        comp.manifest.name
                    )
                } else {
                    cap.and_then(|c| c.not_supported_reason.clone())
                        .unwrap_or_else(|| {
                            format!(
                                "scenario `{scenario}` is not supported by `{}`",
                                comp.manifest.name
                            )
                        })
                };
                unsupported.push(UnsupportedRivalRecord {
                    rival: comp.manifest.name.clone(),
                    display_name: comp.manifest.display_name.clone(),
                    family: scenario.clone(),
                    compile_axis: compile,
                    guarantee_axis: guarantee,
                    reason,
                });
            }
        }
    }
    unsupported
}

/// Audits per-arm lifecycle sequences (`warm` vs `cold`) on a completed cell's
/// trial records and invalidates any mislabeled warm run (e.g. a persistent
/// driver spawning a new engine per job) or cold boundary reuse (`#4778`).
///
/// Returns `true` if any record was invalidated.
pub(crate) fn invalidate_mislabeled_lifecycle_records(
    cell_records: &mut [Layer3TrialRecord],
) -> bool {
    let mut any_invalidated = false;
    let mut by_arm_lifecycle: BTreeMap<(String, LifecycleKind), Vec<usize>> = BTreeMap::new();
    for (idx, rec) in cell_records.iter_mut().enumerate() {
        if rec.rendered_lifetime.is_some() {
            by_arm_lifecycle
                .entry((rec.key.arm.clone(), rec.lifecycle))
                .or_default()
                .push(idx);
        } else if rec.family == "rendered" {
            any_invalidated = true;
            let detail = format!(
                "lifecycle audit failed for `{}` ({}): rendered trial missing `rendered_lifetime` evidence",
                rec.key.arm,
                rec.lifecycle.label(),
            );
            let breach = InvalidationState::InvalidatedOracle {
                reason: detail.clone(),
            };
            rec.invalidation = rec.invalidation.combine(&breach);
            rec.same_work_ok = false;
            rec.oracle_ok = false;
            rec.verified_results = 0;
            match &mut rec.failed_reason {
                Some(existing) => {
                    existing.push_str("; ");
                    existing.push_str(&detail);
                }
                None => rec.failed_reason = Some(detail),
            }
        }
    }
    for ((arm, lifecycle), indices) in by_arm_lifecycle {
        let evidence: Vec<&crate::types::RenderedLifetimeEvidence> = indices
            .iter()
            .filter_map(|&idx| cell_records[idx].rendered_lifetime.as_ref())
            .collect();
        if evidence.is_empty() {
            continue;
        }
        // Only require persistent browser processes when any trial claims browser reuse
        // or the scenario is a browser-backed crawl whose adapter declares warm browser reuse.
        let browser_condition = if evidence
            .iter()
            .any(|e| e.browser_lifetime == crate::types::BrowserLifetimeScope::ReusedAcrossJobs)
        {
            crate::witness::rendered::BrowserLifetimeCondition::PersistentAcrossJobs
        } else {
            crate::witness::rendered::BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob
        };
        let verdict = crate::witness::rendered::verify_lifecycle_sequence(
            lifecycle,
            &evidence,
            browser_condition,
        );
        if !verdict.ok {
            any_invalidated = true;
            let detail = format!(
                "lifecycle audit failed for `{arm}` ({}): {}",
                lifecycle.label(),
                verdict.violations.join("; ")
            );
            let breach = InvalidationState::InvalidatedOracle {
                reason: detail.clone(),
            };
            for idx in indices {
                let rec = &mut cell_records[idx];
                rec.invalidation = rec.invalidation.combine(&breach);
                rec.same_work_ok = false;
                rec.oracle_ok = false;
                rec.verified_results = 0;
                match &mut rec.failed_reason {
                    Some(existing) => {
                        existing.push_str("; ");
                        existing.push_str(&detail);
                    }
                    None => rec.failed_reason = Some(detail.clone()),
                }
            }
        }
    }
    any_invalidated
}

/// Injects a unique per-run `GOODFETCH_BENCH_RUN_LABEL` environment variable
/// into container-scaffold profiles so post-trial verification can detect and
/// clean up surviving containers/pods/volumes belonging to this run (#4744).
pub(crate) fn inject_compare_container_run_label(
    competitor: &LoadedCompetitor,
    profile: &mut crate::competitor::ProfileMapping,
    pg_port: u16,
    scope: &str,
) -> Option<String> {
    competitor.manifest.container.as_ref()?;
    let label = format!(
        "compare-{}-{}-{pg_port}-{scope}",
        competitor.manifest.name,
        std::process::id()
    );
    profile
        .env
        .insert(BENCH_POD_RUN_ENV.to_owned(), label.clone());
    Some(label)
}

pub(crate) fn propagate_surviving_containers_to_records(
    records: &mut [Layer3TrialRecord],
    product: &str,
    lifecycle: LifecycleKind,
    leaked_count: u32,
    reason: &str,
) {
    for rec in records {
        if rec.product == product && rec.lifecycle == lifecycle {
            rec.surviving_children = rec.surviving_children.saturating_add(leaked_count);
            rec.same_work_ok = false;
            rec.oracle_ok = false;
            rec.verified_results = 0;
            append_failed_reason(&mut rec.failed_reason, reason);
        }
    }
}

fn verify_and_propagate_surviving_containers(
    records: &mut [Layer3TrialRecord],
    product: &str,
    lifecycle: LifecycleKind,
    guard: ContainerRunLabelGuard,
) {
    let run_label = guard.run_label().to_owned();
    match guard.verify_and_cleanup() {
        Ok(0) => {}
        Ok(leaked) => {
            let reason = format!(
                "container scaffold left {leaked} surviving container(s) matching {BENCH_POD_RUN_LABEL}={run_label}"
            );
            propagate_surviving_containers_to_records(records, product, lifecycle, leaked, &reason);
        }
        Err(err) => {
            let reason = format!(
                "failed verifying surviving containers for {BENCH_POD_RUN_LABEL}={run_label}: {err}"
            );
            propagate_surviving_containers_to_records(records, product, lifecycle, 1, &reason);
        }
    }
}

fn append_failed_reason(slot: &mut Option<String>, addition: &str) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(addition);
        }
        None => *slot = Some(addition.to_owned()),
    }
}

fn evaluate_container_pod_contract(
    comp: &LoadedCompetitor,
    exec: &AdapterTrialExecution,
) -> (Vec<String>, u32) {
    let Some(container_manifest) = &comp.manifest.container else {
        return (Vec::new(), 0);
    };
    let Some(output) = &exec.output else {
        return (Vec::new(), 0);
    };
    match &output.container_pod {
        None => (
            vec![
                "container scaffold trial did not emit `container_pod` telemetry and completeness evidence"
                    .to_owned(),
            ],
            0,
        ),
        Some(evidence) => {
            let violations = validate_container_pod_evidence(container_manifest, evidence);
            (violations, evidence.surviving_containers)
        }
    }
}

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

fn count_observed_200_requests(scenario: &str, observations: Option<&serde_json::Value>) -> u64 {
    let Some(obs) = observations else {
        return 0;
    };
    if let Ok(received) = ReceivedRequests::read(obs) {
        let distinct: std::collections::BTreeSet<(&str, &str)> = received
            .of_the_case()
            .filter(|req| {
                req.status == Some(200) && matches_scenario_host(scenario, &req.host, &req.target)
            })
            .map(|req| (req.host.as_str(), req.target.as_str()))
            .collect();
        return distinct.len() as u64;
    }
    if obs.get("mode").and_then(serde_json::Value::as_str) == Some("benchmark_counters")
        && let Some(hosts) = obs.get("hosts").and_then(serde_json::Value::as_object)
    {
        return hosts
            .iter()
            .filter(|(host, _)| matches_scenario_host_name(scenario, host))
            .filter_map(|(_, snap)| {
                let status_200 = snap
                    .get("statuses")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|statuses| statuses.get("200"))
                    .and_then(serde_json::Value::as_u64)?;
                let count = snap
                    .get("case_requests")
                    .and_then(serde_json::Value::as_u64)
                    .map_or(status_200, |case_reqs| status_200.min(case_reqs));
                Some(count)
            })
            .sum();
    }
    0
}

struct ScenarioWitnessResults {
    verified: u64,
    false_success: u64,
    same_work_ok: bool,
    oracle_ok: bool,
    verification_err: Option<String>,
    witness_eligibility: crate::types::WitnessEligibility,
    extraction_f1: Option<f64>,
    extraction_rouge_lsum: Option<f64>,
    collie_actions: Option<collie::CollieActionSummary>,
    action_witness: Option<collie::ActionTrialVerdict>,
    antibot_w8: Option<crate::antibot_w8::AntibotW8TrialEvidence>,
}

fn evaluate_scenario_witnesses(
    arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: Option<&serde_json::Value>,
    extraction_answers: Option<&goodfetch_test_support::ArticleAnswers>,
    w8_oracle_answers: Option<&BTreeMap<String, serde_json::Value>>,
) -> ScenarioWitnessResults {
    let observed_200 = count_observed_200_requests(scenario, observations);
    let exited_ok = matches!(exec.termination, RunTermination::Exited { code: Some(0) });
    let (adapter_ok, adapter_reported, adapter_items, collie_actions, handler_calls) = exec
        .output
        .as_ref()
        .map_or((false, 0, &[][..], None, None), |o| {
            (
                exited_ok && o.ok,
                o.pages_fetched,
                o.items.as_slice(),
                o.collie_actions.clone(),
                o.handler_calls,
            )
        });
    let extraction_verdict = (scenario == "extraction").then(|| {
        let fmt = crate::witness::snapshot::ExtractionFormat::from_spec(spec).ok();
        evaluate_extraction_oracle(exec, extraction_answers, spec.expected_pages, fmt)
    });
    let handled_verdict = (scenario == "handled").then(|| {
        crate::witness::handled::verify_handled_trial(
            spec,
            adapter_ok,
            adapter_reported,
            adapter_items,
            observations,
            extraction_answers,
            handler_calls,
        )
    });
    let rendered_verdict = evaluate_rendered_if_applicable(
        scenario,
        spec,
        exec,
        adapter_ok,
        adapter_reported,
        adapter_items,
        observations,
    );
    let raw_visit_verdict = evaluate_raw_visit_if_applicable(
        scenario,
        spec,
        adapter_ok,
        adapter_reported,
        adapter_items,
        observations,
    );
    let action_verdict = (scenario == collie::COLLIE_SCENARIO_NAME).then(|| {
        evaluate_collie_action_witness(arm_name, spec, adapter_ok, collie_actions.as_ref())
    });
    let w8_verdict = evaluate_w8_if_applicable(
        arm_name,
        scenario,
        spec,
        exec,
        adapter_ok,
        adapter_items,
        observations,
        w8_oracle_answers,
    );
    let witness_eligibility = handled_verdict
        .as_ref()
        .map(|v| v.eligibility.clone())
        .or_else(|| rendered_verdict.as_ref().map(|v| v.eligibility.clone()))
        .or_else(|| raw_visit_verdict.as_ref().map(|v| v.eligibility.clone()))
        .or_else(|| action_verdict.as_ref().map(|v| v.eligibility.clone()))
        .or_else(|| w8_verdict.as_ref().map(|v| v.eligibility.clone()))
        .unwrap_or(crate::types::WitnessEligibility::Eligible);
    let (verified, false_success, same_work_ok, oracle_ok, verification_err) =
        evaluate_trial_verification(
            arm_name,
            scenario,
            spec,
            adapter_ok,
            adapter_reported,
            observed_200,
            action_verdict.as_ref(),
            extraction_verdict.as_ref(),
            handled_verdict.as_ref(),
            rendered_verdict.as_ref(),
            raw_visit_verdict.as_ref(),
            w8_verdict.as_ref(),
        );
    let (extraction_f1, extraction_rouge_lsum) =
        extraction_verdict.map_or((None, None), |v| (v.mean_f1, v.mean_rouge_lsum));
    ScenarioWitnessResults {
        verified,
        false_success,
        same_work_ok,
        oracle_ok,
        verification_err,
        witness_eligibility,
        extraction_f1,
        extraction_rouge_lsum,
        collie_actions,
        action_witness: action_verdict,
        antibot_w8: w8_verdict.map(|v| v.evidence),
    }
}

fn evaluate_rendered_if_applicable(
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    adapter_ok: bool,
    adapter_reported: u64,
    adapter_items: &[crate::adapter::AdapterItem],
    observations: Option<&serde_json::Value>,
) -> Option<crate::witness::rendered::RenderedTrialVerdict> {
    (scenario == "rendered").then(|| {
        let contract = crate::witness::rendered::RenderedExpectedContract::from_spec(spec);
        let browser_launched = exec.output.as_ref().is_some_and(|o| o.browser_launched);
        let rendered_lifetime = exec
            .output
            .as_ref()
            .and_then(|o| o.rendered_lifetime.as_ref());
        crate::witness::rendered::verify_rendered_trial(
            &crate::witness::rendered::RenderedTrialInput {
                spec,
                adapter_ok,
                reported_pages: adapter_reported,
                items: adapter_items,
                browser_launched,
                observations,
                rendered_lifetime,
                contract: &contract,
            },
        )
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "W8 witness evaluation threads arm name, scenario, trial spec, execution output, observations, and oracle answers"
)]
fn evaluate_w8_if_applicable(
    arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    adapter_ok: bool,
    adapter_items: &[crate::adapter::AdapterItem],
    observations: Option<&serde_json::Value>,
    w8_oracle_answers: Option<&BTreeMap<String, serde_json::Value>>,
) -> Option<crate::witness::antibot_w8::W8TrialVerdict> {
    let empty_w8_answers = BTreeMap::new();
    crate::antibot_w8::is_w8_scenario(scenario).then(|| {
        let browser_launched = exec.output.as_ref().is_some_and(|o| o.browser_launched);
        crate::witness::antibot_w8::evaluate_w8_trial(&crate::witness::antibot_w8::W8TrialInput {
            arm: arm_name,
            spec,
            adapter_ok,
            browser_launched,
            items: adapter_items,
            observations,
            oracle_answers: w8_oracle_answers.unwrap_or(&empty_w8_answers),
        })
    })
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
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
    invalidation: &InvalidationState,
) -> Layer3TrialRecord {
    build_trial_record_with_allocator(
        req,
        commit,
        host,
        comp,
        arm_name,
        scenario,
        compile,
        guarantee,
        block,
        attempt_id,
        spec,
        exec,
        observations,
        extraction_answers,
        None,
        invalidation,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "trial record assembly captures the complete Layer 3 pairing key, allocator variant, and observation state"
)]
fn build_trial_record_with_allocator(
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
    w8_oracle_answers: Option<&BTreeMap<String, serde_json::Value>>,
    invalidation: &InvalidationState,
    allocator_override: Option<&str>,
) -> Layer3TrialRecord {
    let w = evaluate_scenario_witnesses(
        arm_name,
        scenario,
        spec,
        exec,
        observations,
        extraction_answers,
        w8_oracle_answers,
    );
    let delivery_timing = exec
        .output
        .as_ref()
        .and_then(|o| o.delivery_timing)
        .map(|timing| timing.with_verified_steady_rate(w.verified));
    let wall_ms = (exec.usage.wall_seconds * 1000.0).max(0.001);
    let key = build_trial_pairing_key(
        req,
        commit,
        host,
        comp,
        arm_name,
        scenario,
        compile,
        guarantee,
        block,
        attempt_id,
        spec,
        exec.lifecycle,
        allocator_override,
    );

    let (container_violations, container_survivors) = evaluate_container_pod_contract(comp, exec);
    let mut verified_results = w.verified;
    let mut same_work_ok = w.same_work_ok;
    let mut oracle_ok = w.oracle_ok;
    let mut failed_reason = resolve_trial_failed_reason(exec, w.verification_err);
    let surviving_children = exec.surviving_children.saturating_add(container_survivors);
    if !container_violations.is_empty() {
        verified_results = 0;
        same_work_ok = false;
        oracle_ok = false;
        append_failed_reason(&mut failed_reason, &container_violations.join("; "));
    }

    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key,
        family: scenario.to_owned(),
        product: comp.manifest.name.clone(),
        lifecycle: exec.lifecycle,
        network_profile: req.network_profile,
        window_ms: wall_ms,
        wall_ms,
        verified_results,
        false_success_count: w.false_success,
        same_work_ok,
        oracle_ok,
        timed_out: matches!(exec.termination, RunTermination::TimedOut),
        failed_reason,
        usage: exec.usage.clone(),
        client_usage: None,
        external_service_charge_usd: None,
        surviving_children,
        open_loop: None,
        latency_histogram: None,
        invalidation: invalidation.clone(),
        archived: false,
        archived_at_utc: None,
        redo_generation: 0,
        redo_seed: None,
        redo_reason: None,
        extraction_f1: w.extraction_f1,
        extraction_rouge_lsum: w.extraction_rouge_lsum,
        collie_actions: w.collie_actions,
        delivery_timing,
        witness_eligibility: w.witness_eligibility,
        rendered_lifetime: exec
            .output
            .as_ref()
            .and_then(|o| o.rendered_lifetime.clone()),
        action_witness: w.action_witness,
        provenance: Some(build_trial_provenance(
            req,
            host,
            comp,
            arm_name,
            scenario,
            compile,
            guarantee,
            exec,
            allocator_override,
        )),
        antibot_w8: w.antibot_w8,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "provenance assembly gathers verified shipped binary, cache, sandbox, and guarantee metadata for one trial"
)]
fn build_trial_provenance(
    req: &CompareRequest,
    host: &HostIdentity,
    comp: &LoadedCompetitor,
    arm_name: &str,
    scenario: &str,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
    exec: &AdapterTrialExecution,
    allocator_override: Option<&str>,
) -> crate::types::TrialProvenance {
    let base_arm = arm_name.strip_suffix("@previous").unwrap_or(arm_name);
    let first_party = crate::types::is_first_party_arm_name(base_arm);
    let shipped = ShippedBinariesMetadata::from_host(host).unwrap_or_default();
    let shipped_for_axis = if first_party {
        shipped.for_axis(compile)
    } else {
        None
    };

    let (binary_target_triple, binary_path, binary_sha256, used_linked_fallback) =
        if let Some(verified) = shipped_for_axis {
            (
                Some(verified.build_info.target_triple.clone()),
                Some(verified.path.display().to_string()),
                (!verified.sha256.is_empty()).then(|| verified.sha256.clone()),
                false,
            )
        } else if first_party {
            (None, None, None, true)
        } else {
            let variant_path = allocator_override
                .filter(|_| comp.manifest.build_variants.len() > 1)
                .map(|alloc| format!("{}-{}-{alloc}", comp.manifest.name, compile.label()));
            (None, variant_path, None, false)
        };

    let rendered_lt = exec
        .output
        .as_ref()
        .and_then(|o| o.rendered_lifetime.as_ref());
    let requested_cache = rendered_lt.map_or(host.page_cache_mode, |lt| lt.requested_page_cache);
    let executable_cache_evidence = if let Some(lt) = rendered_lt {
        if lt.requested_page_cache == PageCacheMode::Unchanged {
            crate::types::ExecutableCacheEvidence::NotRequired
        } else if lt.applied_page_cache == lt.requested_page_cache {
            crate::types::ExecutableCacheEvidence::Verified {
                applied: lt.applied_page_cache,
                method: "rendered_lifetime_probe".to_owned(),
            }
        } else {
            crate::types::ExecutableCacheEvidence::Mismatched {
                requested: lt.requested_page_cache,
                applied: lt.applied_page_cache,
            }
        }
    } else if requested_cache == PageCacheMode::Unchanged {
        crate::types::ExecutableCacheEvidence::NotRequired
    } else if host.capabilities.can_evict_executable_page_cache {
        crate::types::ExecutableCacheEvidence::Verified {
            applied: requested_cache,
            method: "host_backend_prepare_page_cache".to_owned(),
        }
    } else {
        crate::types::ExecutableCacheEvidence::Missing {
            reason: "host backend lacks executable page-cache eviction capability".to_owned(),
        }
    };

    let declared_guarantees = comp
        .manifest
        .scenarios
        .get(scenario)
        .map(|cap| {
            cap.guarantees
                .iter()
                .map(|g| g.label().to_owned())
                .collect()
        })
        .unwrap_or_default();
    let default_pacing_override = (base_arm == "foxhound" && guarantee == GuaranteeAxis::Default)
        .then(|| crate::types::DefaultPacingOverride {
            declared_delay_ms: Some(0),
            declared_domain_concurrency: Some(req.concurrency.max(1)),
            normal_work_preserved: true,
            weakened_non_pacing_controls: Vec::new(),
        });

    crate::types::TrialProvenance {
        binary_target_triple,
        binary_path,
        binary_sha256,
        declared_shared_binary: first_party && shipped_for_axis.is_some(),
        used_linked_fallback,
        undeclared_binary_reuse: false,
        requested_executable_cache: Some(requested_cache),
        executable_cache_evidence,
        document_cache_state: None,
        expected_browser_sandbox: None,
        observed_browser_sandbox: rendered_lt.map(|lt| lt.sandbox.clone()),
        declared_guarantees,
        required_guarantees: Vec::new(),
        unavoidable_clean_stop_work: None,
        recovery_capability: None,
        version_track: Some(crate::types::ComparisonVersionTrack::Functional),
        default_pacing_override,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pairing key assembly threads all orthogonal Layer 3 experimental axes"
)]
fn build_trial_pairing_key(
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
    lifecycle: LifecycleKind,
    allocator_override: Option<&str>,
) -> PairingKey {
    let workload_digest = compute_workload_digest(
        scenario,
        req.pages.max(1),
        spec.concurrency,
        req.network_profile,
        lifecycle,
        guarantee,
    );
    let allocator = allocator_override.map(str::to_owned).or_else(|| {
        comp.manifest
            .profiles
            .get(compile, guarantee)
            .map(|p| p.allocator.clone())
    });
    PairingKey {
        campaign: req.campaign.clone(),
        product_version: comp.manifest.version.clone(),
        commit: commit.to_owned(),
        run_id: format!("run-{}", req.seed),
        host_id: host.host_hard_hash.clone(),
        workload_digest,
        workload_size: Some(req.pages.max(1)),
        allocator,
        settings_profile: Some(guarantee.label().to_owned()),
        compile_axis: compile,
        guarantee_axis: guarantee,
        concurrency: spec.concurrency,
        block,
        task: "primary".to_owned(),
        arm: arm_name.to_owned(),
        attempt_id: attempt_id.to_owned(),
    }
}

fn evaluate_raw_visit_if_applicable(
    scenario: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    adapter_reported: u64,
    adapter_items: &[crate::adapter::AdapterItem],
    observations: Option<&serde_json::Value>,
) -> Option<crate::witness::raw_visit::RawVisitTrialVerdict> {
    if !crate::witness::raw_visit::is_raw_visit_scenario(scenario) {
        return None;
    }
    Some(crate::witness::raw_visit::evaluate_raw_visit_trial(
        &crate::witness::raw_visit::RawVisitTrialInput {
            scenario,
            seed_url: &spec.seed_url,
            expected_pages: spec.expected_pages,
            respect_robots: spec.respect_robots,
            adapter_ok,
            reported_pages: adapter_reported,
            items: adapter_items,
            observations,
        },
    ))
}

fn resolve_trial_failed_reason(
    exec: &AdapterTrialExecution,
    verification_err: Option<String>,
) -> Option<String> {
    exec.diagnostic.clone().or(verification_err).or_else(|| {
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
    })
}

fn compute_workload_digest(
    scenario: &str,
    pages: u64,
    concurrency: u32,
    network_profile: NetworkLatencyProfile,
    lifecycle: LifecycleKind,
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
    hasher.update(guarantee.label().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn project_witness_verdict(
    adapter_ok: bool,
    eligible: bool,
    verified_pages: u64,
    false_success_count: u64,
    ok: bool,
    failure_reason: Option<&String>,
) -> (u64, u64, bool, bool, Option<String>) {
    let err = adapter_ok.then(|| failure_reason.cloned()).flatten();
    if !eligible {
        return (0, 0, false, false, err);
    }
    (verified_pages, false_success_count, ok, ok, err)
}

fn evaluate_collie_action_witness(
    arm_name: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    collie_actions: Option<&collie::CollieActionSummary>,
) -> collie::ActionTrialVerdict {
    let expected_mode = expected_guard_mode_for_spec(arm_name, spec);
    let planned_tasks = resolve_collie_planned_tasks(spec);
    let enforce_collie_provenance = matches!(
        arm_name,
        collie::COLLIE_GUARD_ON_ARM | collie::COLLIE_GUARD_OFF_ARM
    );
    let input = crate::witness::action::ActionTrialInput {
        arm: arm_name.to_owned(),
        expected_mode,
        planned_tasks,
        adapter_ok,
        summary: collie_actions.cloned(),
        enforce_collie_provenance,
    };
    crate::witness::action::evaluate_action_trial(&input)
}

fn resolve_collie_planned_tasks(spec: &AdapterTrialSpec) -> Vec<collie::PlannedActionTask> {
    if let Some(raw_plan) = spec.extra.get("plan")
        && let Ok(plan) =
            serde_json::from_value::<Vec<collie::ActionabilityTaskPlan>>(raw_plan.clone())
        && !plan.is_empty()
    {
        return crate::witness::action::ActionTrialInput::planned_tasks_from_plan(&plan);
    }
    let canonical = collie::collie_actionability_tasks();
    let count = usize::try_from(spec.expected_pages).unwrap_or(canonical.len());
    canonical
        .into_iter()
        .take(count)
        .map(|p| collie::PlannedActionTask::from_task_plan(&p))
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "trial verification combines HTTP oracle counts with Collie action, extraction, handled, rendered, and raw-visit verdicts"
)]
fn evaluate_trial_verification(
    _arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    adapter_reported: u64,
    observed_200: u64,
    action_verdict: Option<&collie::ActionTrialVerdict>,
    extraction_verdict: Option<&ExtractionOracleVerdict>,
    handled_verdict: Option<&crate::witness::handled::HandledTrialVerdict>,
    rendered_verdict: Option<&crate::witness::rendered::RenderedTrialVerdict>,
    raw_visit_verdict: Option<&crate::witness::raw_visit::RawVisitTrialVerdict>,
    w8_verdict: Option<&crate::witness::antibot_w8::W8TrialVerdict>,
) -> (u64, u64, bool, bool, Option<String>) {
    if let Some(v) = w8_verdict {
        let err = v.failure_reason.clone();
        if !v.eligibility.is_eligible() {
            return (0, 0, false, false, err);
        }
        let verified_tasks = if adapter_ok && v.same_work_ok {
            v.verified_tasks
        } else {
            0
        };
        return (
            verified_tasks,
            v.false_success_count,
            adapter_ok && v.same_work_ok,
            adapter_ok && v.ok,
            err,
        );
    }
    if let Some(v) = handled_verdict {
        return project_witness_verdict(
            adapter_ok,
            v.eligibility.is_eligible(),
            v.verified_pages,
            v.false_success_count,
            v.ok,
            v.failure_reason.as_ref(),
        );
    }
    if let Some(v) = rendered_verdict {
        return project_witness_verdict(
            adapter_ok,
            v.eligibility.is_eligible(),
            v.verified_pages,
            v.false_success_count,
            v.ok,
            v.failure_reason.as_ref(),
        );
    }
    if let Some(v) = raw_visit_verdict {
        return project_witness_verdict(
            adapter_ok,
            v.eligibility.is_eligible(),
            v.verified_pages,
            v.false_success_count,
            v.ok,
            v.failure_reason.as_ref(),
        );
    }
    if let Some(verdict) = extraction_verdict {
        return project_extraction_verdict(
            adapter_ok,
            adapter_reported,
            observed_200,
            spec.expected_pages,
            verdict,
        );
    }
    if let Some(v) = action_verdict {
        let err = adapter_ok.then(|| v.failure_reason.clone()).flatten();
        if !v.eligibility.is_eligible() {
            return (0, 0, false, false, err);
        }
        let verified_pages = if adapter_ok && v.same_work_ok {
            v.totals.total_verified()
        } else {
            0
        };
        // Keep contradicted successes (`false_success_count`) strictly separate
        // from tool failures (`totals.tool_failed`) and invalid observations
        // (`totals.invalid_observation`, `#4779`).
        let contradicted = v.totals.reported_success_contradicted_by_site;
        return (verified_pages, contradicted, v.same_work_ok, v.ok, err);
    }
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
    (
        0,
        0,
        false,
        false,
        Some("collie scenario trial missing independent action witness verdict".to_owned()),
    )
}

fn project_extraction_verdict(
    adapter_ok: bool,
    adapter_reported: u64,
    observed_200: u64,
    expected_pages: u64,
    verdict: &ExtractionOracleVerdict,
) -> (u64, u64, bool, bool, Option<String>) {
    let verified = if adapter_ok {
        observed_200
            .min(adapter_reported)
            .min(verdict.verified_pages)
    } else {
        0
    };
    let false_success = if adapter_ok {
        adapter_reported.saturating_sub(verified)
    } else {
        0
    };
    let same_work_ok = adapter_ok && verdict.ok && verified >= expected_pages;
    let oracle_ok = adapter_ok
        && verdict.ok
        && observed_200 >= expected_pages
        && verdict.verified_pages >= expected_pages
        && false_success == 0;
    let err = adapter_ok.then(|| verdict.failure_reason.clone()).flatten();
    (verified, false_success, same_work_ok, oracle_ok, err)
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

struct ExtractionOracleVerdict {
    verified_pages: u64,
    mean_f1: Option<f64>,
    mean_rouge_lsum: Option<f64>,
    failure_reason: Option<String>,
    ok: bool,
}

fn evaluate_extraction_oracle(
    exec: &AdapterTrialExecution,
    answers: Option<&goodfetch_test_support::ArticleAnswers>,
    expected_pages: u64,
    expected_format: Option<crate::witness::snapshot::ExtractionFormat>,
) -> ExtractionOracleVerdict {
    let Some(answers) = answers.filter(|a| !a.pages.is_empty()) else {
        return ExtractionOracleVerdict {
            verified_pages: 0,
            mean_f1: None,
            mean_rouge_lsum: None,
            failure_reason: Some(
                "extraction oracle missing Proving ground `/article-answers` reference".to_owned(),
            ),
            ok: false,
        };
    };
    let Some(output) = &exec.output else {
        return ExtractionOracleVerdict {
            verified_pages: 0,
            mean_f1: None,
            mean_rouge_lsum: None,
            failure_reason: None,
            ok: false,
        };
    };

    let report = crate::witness::snapshot::verify_article_delivery(
        &output.items,
        answers,
        expected_pages,
        expected_format,
    );
    let (mean_f1, mean_rouge_lsum) = if report.matched_identities == 0 && !output.ok {
        (None, None)
    } else {
        (report.mean_f1, report.mean_rouge_lsum)
    };

    ExtractionOracleVerdict {
        verified_pages: report.verified_pages,
        mean_f1,
        mean_rouge_lsum,
        failure_reason: report.failure_reason,
        ok: report.ok,
    }
}

/// Extracts Foxhound and Spider throughput and peak memory bars for `xtask::targets`,
/// strictly bound to the single explicit named [`TargetsCell`] (#4449).
#[must_use]
pub fn compute_targets_summary(
    views: &[CellThreePlusOneViews],
    cell: &TargetsCell,
) -> TargetsSummary {
    let mut summary = TargetsSummary {
        cell: cell.clone(),
        ..TargetsSummary::default()
    };
    if crate::types::is_descriptive_site_ledger_family(&cell.family) {
        return summary;
    }
    let matching_view = |arm: &str| {
        views.iter().find(|view| {
            view.invalidation.is_valid()
                && view.view1_raw.verified_results > 0
                && view.arm == arm
                && view.family == cell.family
                && view.compile_axis == cell.compile_axis
                && view.guarantee_axis == cell.guarantee_axis
                && view.concurrency == cell.concurrency
                && view.network_profile == cell.network_profile
        })
    };

    if let Some(view) = matching_view("foxhound") {
        let rate = view.view1_raw.throughput_verified_per_sec;
        if rate.is_finite() && rate > 0.0 {
            summary.foxhound_pages_per_sec = Metric::Measured(rate);
        }
        summary.foxhound_peak_memory_bytes = view.view2_per_verified.peak_memory_bytes.clone();
    }
    if let Some(view) = matching_view("spider") {
        let rate = view.view1_raw.throughput_verified_per_sec;
        if rate.is_finite() && rate > 0.0 {
            summary.spider_pages_per_sec = Metric::Measured(rate);
        }
        summary.spider_peak_memory_bytes = view.view2_per_verified.peak_memory_bytes.clone();
        if summary.spider_peak_memory_bytes.is_present()
            && cell.site_pages > 0
            && cell.concurrency > 0
        {
            summary.spider_size_points.push(TargetsSizePoint {
                site_pages: cell.site_pages,
                concurrency: cell.concurrency,
                spider_peak_memory_bytes: summary.spider_peak_memory_bytes.clone(),
            });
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
#[expect(
    clippy::disallowed_types,
    reason = "unit-test mock HostBackend and loopback stub Proving ground use synchronous atomics, mutexes, and TcpListener"
)]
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
            exclude_competitors: Vec::new(),
            scenarios: vec![scenario.to_owned()],
            blocks: 1,
            warmup_iterations: 0,
            pages,
            concurrency: 1,
            lifecycle: LifecycleKind::Cold,
            include_base_default: false,
            allow_dev_slot: true,
            quiet_cores: Vec::new(),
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
            online_config: None,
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

    #[rstest::rstest]
    #[case::raw("raw", GuaranteeAxis::Default, true)]
    #[case::realistic("realistic", GuaranteeAxis::Default, true)]
    #[case::handled("handled", GuaranteeAxis::Default, true)]
    #[case::auto("auto", GuaranteeAxis::Default, true)]
    #[case::polite("polite", GuaranteeAxis::Default, true)]
    #[case::rendered("rendered", GuaranteeAxis::Default, true)]
    #[case::extraction("extraction", GuaranteeAxis::Default, true)]
    #[case::raw_matched("raw", GuaranteeAxis::Matched, false)]
    #[case::realistic_matched("realistic", GuaranteeAxis::Matched, false)]
    #[case::handled_matched("handled", GuaranteeAxis::Matched, false)]
    #[case::auto_matched("auto", GuaranteeAxis::Matched, false)]
    #[case::polite_matched("polite", GuaranteeAxis::Matched, true)]
    #[case::rendered_matched("rendered", GuaranteeAxis::Matched, false)]
    #[case::extraction_matched("extraction", GuaranteeAxis::Matched, false)]
    fn foxhound_crawl_and_comparison_agree_on_robots_txt(
        #[case] scenario: &str,
        #[case] axis: GuaranteeAxis,
        #[case] expected: bool,
    ) {
        use crate::first_party::{EngineTransportMode, foxhound_settings_for_scenario};

        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let req = test_compare_request(ws, "foxhound", scenario, 5, 42);
        let pg = ProvingGroundHandle::connect("127.0.0.1:18080".parse().unwrap());
        let profile = comp.manifest.profiles.get(CompileAxis::Peak, axis).unwrap();
        let (spec, _) = build_compare_trial_inputs(
            &req,
            &pg,
            &ShippedBinariesMetadata::default(),
            None,
            scenario,
            CompileAxis::Peak,
            axis,
            &comp,
            "foxhound",
            profile,
            None,
            scenario == "rendered",
        );
        let crawl = foxhound_settings_for_scenario(
            scenario,
            axis,
            "127.0.0.1",
            &[],
            spec.concurrency,
            EngineTransportMode::Linked,
        );

        assert_eq!(
            crawl.settings_json["site_preferences"]["respect_robots_txt"],
            expected
        );
        assert_eq!(spec.respect_robots, expected);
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
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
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
            &InvalidationState::Valid,
        );
        assert_eq!(rec.verified_results, 0);
        assert!(!rec.same_work_ok);
        assert!(!rec.oracle_ok);
        assert_eq!(rec.failed_reason.as_deref(), Some("partial crawl failure"));
    }

    fn test_collie_page(
        task: &str,
        tool_succeeded: bool,
        oracle_outcome: &str,
        tool_error_code: Option<&str>,
        oracle_observation_valid: bool,
    ) -> collie::ActionabilityPageResult {
        collie::ActionabilityPageResult {
            task: task.to_owned(),
            tool_succeeded,
            oracle_outcome: oracle_outcome.to_owned(),
            verified: oracle_observation_valid && oracle_outcome == "verified",
            actions_attempted: 1,
            actions_succeeded: u64::from(tool_succeeded),
            tool_error_code: tool_error_code.map(str::to_owned),
            oracle_observation_valid,
            oracle_observation_error: (!oracle_observation_valid)
                .then(|| "oracle HTTP 500".to_owned()),
            oracle_missing_effects: u64::from(oracle_outcome == "failed"),
            oracle_extra_effects: u64::from(oracle_outcome == "false_success"),
            oracle_findings: 0,
            initiated_navigation: None,
            navigation_committed: None,
            unique_target_enforced: Some(true),
        }
    }

    fn test_collie_guard_off_spec(tasks: &[&str]) -> AdapterTrialSpec {
        let mut extra = BTreeMap::new();
        extra.insert("guard_mode".to_owned(), serde_json::json!("guard-off"));
        extra.insert("force".to_owned(), serde_json::json!(true));
        let plan: Vec<serde_json::Value> = tasks
            .iter()
            .map(|task| {
                serde_json::json!({
                    "task": task,
                    "steps": [{ "action": "click", "selector": "#target" }],
                })
            })
            .collect();
        extra.insert("plan".to_owned(), serde_json::Value::Array(plan));
        AdapterTrialSpec {
            scenario: collie::COLLIE_SCENARIO_NAME.to_owned(),
            seed_url: "http://1.actionability.test:8080/".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: tasks.len() as u64,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra,
        }
    }

    #[test]
    fn build_trial_record_enforces_provenance_unguarded_mark_on_collie_guard_off() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("collie"), &ws)
            .expect("load collie");
        let req = test_compare_request(ws, "collie", "collie", 1, 2440);
        let host = test_host_identity();
        let spec = test_collie_guard_off_spec(&["actionability/1", "actionability/9"]);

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
                    actions_succeeded: 1,
                    actionability_pages_ran: 2,
                    actionability_pages_right: 2,
                    actionability_results: vec![
                        test_collie_page("actionability/1", true, "verified", None, true),
                        test_collie_page(
                            "actionability/9",
                            false,
                            "verified",
                            Some("target_not_unique"),
                            true,
                        ),
                    ],
                    provenance_unguarded_actions,
                    provenance_forced_missing_unguarded: 0,
                    cdp_commands: Some(10),
                }),
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: None,
        };

        let build = |attempt_id, unguarded| {
            build_trial_record(
                &req,
                "abc123",
                &host,
                &comp,
                collie::COLLIE_GUARD_OFF_ARM,
                collie::COLLIE_SCENARIO_NAME,
                CompileAxis::Base,
                GuaranteeAxis::Matched,
                0,
                attempt_id,
                &spec,
                &make_exec(unguarded),
                None,
                None,
                &InvalidationState::Valid,
            )
        };

        // Missing Provenance unguarded marks -> same_work_ok MUST be false!
        let missing = build("att-missing", Some(0));
        assert!(!missing.same_work_ok);
        assert!(
            missing
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("unguarded")),
            "expected Provenance unguarded reason, got {:?}",
            missing.failed_reason
        );

        // All completed Guard-off actions marked unguarded in Provenance -> same_work_ok true
        // with expected success and persistent-duplicate refusal kept distinct!
        let valid = build("att-valid", Some(1));
        assert!(valid.same_work_ok);
        assert!(valid.oracle_ok);
        assert_eq!(valid.verified_results, 2);
        assert_eq!(valid.false_success_count, 0);
        let aw = valid.action_witness.as_ref().expect("action_witness");
        assert_eq!(aw.totals.expected_success_verified, 1);
        assert_eq!(aw.totals.correctly_refused_persistent_duplicate, 1);
        assert!(aw.forced_dispatch_contract_ok);
        assert!(aw.can_win);
    }

    fn test_collie_guard_off_exec(
        results: Vec<collie::ActionabilityPageResult>,
        actions_succeeded: u64,
        provenance_unguarded_actions: Option<u64>,
    ) -> AdapterTrialExecution {
        let pages = results.len() as u64;
        let right = results.iter().filter(|r| r.verified).count() as u64;
        AdapterTrialExecution {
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
                pages_fetched: pages,
                items: Vec::new(),
                browser_launched: true,
                elapsed_ms: 200.0,
                collie_actions: Some(collie::CollieActionSummary {
                    guard_mode: collie::CollieGuardMode::GuardOff,
                    force: true,
                    actions_attempted: pages,
                    actions_succeeded,
                    actionability_pages_ran: pages,
                    actionability_pages_right: right,
                    actionability_results: results,
                    provenance_unguarded_actions,
                    provenance_forced_missing_unguarded: 0,
                    cdp_commands: Some(12),
                }),
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: None,
        }
    }

    #[test]
    fn build_trial_record_separates_tool_failure_invalid_observation_and_contradicted_success() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("collie"), &ws)
            .expect("load collie");
        let req = test_compare_request(ws, "collie", "collie", 1, 4779);
        let host = test_host_identity();
        let spec = test_collie_guard_off_spec(&[
            "actionability/1",
            "actionability/2",
            "actionability/8",
            "actionability/9",
        ]);
        let exec = test_collie_guard_off_exec(
            vec![
                test_collie_page("actionability/1", true, "unknown", None, false),
                test_collie_page(
                    "actionability/2",
                    false,
                    "failed",
                    Some("deadline_exceeded"),
                    true,
                ),
                test_collie_page("actionability/8", true, "false_success", None, true),
                test_collie_page(
                    "actionability/9",
                    false,
                    "verified",
                    Some("target_not_unique"),
                    true,
                ),
            ],
            2,
            Some(2),
        );

        let rec = build_trial_record(
            &req,
            "abc123",
            &host,
            &comp,
            collie::COLLIE_GUARD_OFF_ARM,
            collie::COLLIE_SCENARIO_NAME,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-mixed",
            &spec,
            &exec,
            None,
            None,
            &InvalidationState::Valid,
        );
        // Only the site-contradicted success (`actionability/8`) enters `false_success_count`;
        // `actionability/2` is ToolFailed and `actionability/1` is InvalidObservation.
        assert_eq!(rec.false_success_count, 1);
        assert!(!rec.same_work_ok);
        assert!(!rec.oracle_ok);
        let aw = rec.action_witness.as_ref().expect("action_witness");
        assert_eq!(aw.arm, collie::COLLIE_GUARD_OFF_ARM);
        assert!(aw.totals.reconciles_to_plan());
        assert_eq!(aw.totals.planned_tasks, 4);
        assert_eq!(aw.totals.correctly_refused_persistent_duplicate, 1);
        assert_eq!(aw.totals.tool_failed, 1);
        assert_eq!(aw.totals.reported_success_contradicted_by_site, 1);
        assert_eq!(aw.totals.invalid_observation, 1);
        assert_eq!(aw.totals.forced_dispatch_without_intended_effect, 1);
        assert!(!aw.can_win);

        // Comparison report exposes the full breakdown and preserves responsible arm.
        let report = collie::build_collie_scenario_report(&[rec], None).expect("collie report");
        let row = &report.cells[0].rows[0];
        assert_eq!(row.arm, collie::COLLIE_GUARD_OFF_ARM);
        assert_eq!(row.action_totals.invalid_observation, 1);
        assert_eq!(row.action_totals.tool_failed, 1);
        assert_eq!(row.action_totals.reported_success_contradicted_by_site, 1);
        assert!(!row.can_win);
        let md = report.format_markdown();
        assert!(md.contains("Action Witness Breakdown"));
        assert!(md.contains("Refused duplicate"));
        assert!(md.contains("Invalid obs"));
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
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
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
            &InvalidationState::Valid,
        );
        rec.verified_results = 5;
        rec.same_work_ok = true;
        rec.oracle_ok = true;
        rec.witness_eligibility = crate::types::WitnessEligibility::Eligible;
        rec.failed_reason = None;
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

    struct MockCompareBackend {
        probes: Vec<crate::types::HostProbe>,
        probe_calls: std::sync::atomic::AtomicUsize,
        recorded_pinned_cores: tokio::sync::Mutex<Vec<Vec<u32>>>,
        cgroup_v2_available: bool,
        canonical_chrome_error: Option<String>,
    }

    impl MockCompareBackend {
        fn new(probes: Vec<crate::types::HostProbe>) -> Self {
            Self {
                probes,
                probe_calls: std::sync::atomic::AtomicUsize::new(0),
                recorded_pinned_cores: tokio::sync::Mutex::new(Vec::new()),
                cgroup_v2_available: false,
                canonical_chrome_error: None,
            }
        }

        fn with_canonical_chrome_error(mut self, detail: impl Into<String>) -> Self {
            self.canonical_chrome_error = Some(detail.into());
            self
        }

        fn quiet_probe() -> crate::types::HostProbe {
            crate::types::HostProbe {
                cpu_idle_percent: Some(98.5),
                cpu_psi_some_avg10: Some(0.1),
                memory_psi_some_avg10: Some(0.0),
                memory_available_percent: Some(75.0),
                memory_pressure_critical: false,
                io_psi_some_avg10: Some(0.1),
                disk_busy_percent: Some(1.0),
                thermal_state: crate::types::ThermalState::Nominal,
                reserved_cores_idle_percent: Some(98.5),
                thp_state: crate::types::TransparentHugePagesState::Madvise,
                active_conflicting_processes: Vec::new(),
            }
        }

        fn next_probe(&self) -> crate::types::HostProbe {
            let idx = self
                .probe_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.probes
                .get(idx)
                .or_else(|| self.probes.last())
                .cloned()
                .unwrap_or_else(Self::quiet_probe)
        }

        fn recorded_cores(&self) -> Vec<Vec<u32>> {
            self.recorded_pinned_cores.blocking_lock().clone()
        }
    }

    impl HostBackend for MockCompareBackend {
        fn capabilities(&self) -> crate::types::HostCapabilities {
            crate::types::HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: crate::types::CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem: true,
                supports_uncached_data_reads: true,
                optional: crate::types::OptionalCapabilities {
                    perf_event_paranoid: crate::types::OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                    cgroup_v2: if self.cgroup_v2_available {
                        crate::types::OptionalCapabilityState::Available {
                            detail: "delegated".to_owned(),
                        }
                    } else {
                        crate::types::OptionalCapabilityState::Unavailable {
                            reason: "test".to_owned(),
                        }
                    },
                    tc_netem: crate::types::OptionalCapabilityState::Available {
                        detail: "test".to_owned(),
                    },
                    valgrind: crate::types::OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                    samply: crate::types::OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                },
            }
        }

        fn probe(&self) -> Result<crate::types::HostProbe, crate::types::HostError> {
            Ok(self.next_probe())
        }

        fn probe_reserved_cores(
            &self,
            _reserved_cores: &[u32],
        ) -> Result<crate::types::HostProbe, crate::types::HostError> {
            Ok(self.next_probe())
        }

        fn build_identity(
            &self,
            ctx: &IdentityContext,
        ) -> Result<HostIdentity, crate::types::HostError> {
            Ok(HostIdentity::from_parts(
                crate::identity::HostSystemMetadata {
                    hardware: "Mock CCX53".to_owned(),
                    os: "Linux".to_owned(),
                    kernel: "6.8.0".to_owned(),
                    arch: "x86_64".to_owned(),
                    cpu_model: "AMD EPYC".to_owned(),
                    cpu_stepping: Some("1".to_owned()),
                    cpu_microcode: Some("0x1".to_owned()),
                    logical_cpus: 8,
                    physical_memory_bytes: Some(32 * 1024 * 1024 * 1024),
                    smt_enabled: Some(true),
                    numa_nodes: Some(1),
                    cpu_governor: Some("performance".to_owned()),
                    turbo_enabled: Some(false),
                    hostname: Some("mock-ccx53".to_owned()),
                    captured_at: Some(format_utc_now()),
                    transient_notes: BTreeMap::new(),
                },
                self.capabilities(),
                crate::types::TransparentHugePagesState::Madvise,
                ctx.to_build_params(),
            ))
        }

        fn prepare_page_cache(
            &self,
            _executable: &Path,
            _mode: PageCacheMode,
        ) -> Result<(), crate::types::HostError> {
            Ok(())
        }

        fn run_workload(
            &self,
            spec: &crate::types::CommandSpec,
        ) -> Result<crate::types::WorkloadRun, crate::types::HostError> {
            self.recorded_pinned_cores
                .blocking_lock()
                .push(spec.pinned_cores.clone());
            if let Some(pos) = spec.args.iter().position(|a| a == "--out")
                && let Some(out_path) = spec.args.get(pos + 1)
            {
                let payload = AdapterTrialOutput {
                    ok: true,
                    error: None,
                    pages_fetched: 1,
                    items: Vec::new(),
                    browser_launched: false,
                    elapsed_ms: 10.0,
                    collie_actions: None,
                    delivery_timing: None,
                    handler_calls: None,
                    handled_mode: None,
                    rendered_lifetime: None,
                    container_pod: None,
                };
                let encoded = serde_json::to_vec(&payload).expect("encode mock output");
                std::fs::write(out_path, encoded).expect("write mock out.json");
            }
            Ok(crate::types::WorkloadRun {
                termination: RunTermination::Exited { code: Some(0) },
                usage: crate::types::ProcessTreeUsage {
                    wall_seconds: 0.01,
                    cpu: crate::types::Metric::Measured(crate::types::CpuUsage {
                        user_seconds: 0.005,
                        system_seconds: 0.001,
                    }),
                    peak_memory_bytes: crate::types::Metric::Measured(1024 * 1024),
                    ram_gb_seconds: crate::types::Metric::Measured(0.000_01),
                    memory_samples: 1,
                    memory_sample: crate::types::MemorySample::not_applicable(),
                    processes_observed: 1,
                },
                surviving_children: 0,
            })
        }

        fn resolve_canonical_chrome(&self) -> Result<CanonicalChrome, String> {
            if let Some(detail) = &self.canonical_chrome_error {
                return Err(detail.clone());
            }
            Ok(CanonicalChrome {
                executable: std::env::current_exe().map_err(|err| {
                    format!("failed resolving current_exe for mock canonical Chrome: {err}")
                })?,
                version_string: crate::chrome::ambient_expected_chrome_version()
                    .unwrap_or_else(|| "Google Chrome for Testing 0.0.0.0".to_owned()),
                browsers_path: None,
            })
        }
    }

    fn write_mock_competitor(
        registry_dir: &Path,
        name: &str,
        lifecycles: &[&str],
        run_cmd: &[String],
    ) {
        write_mock_competitor_with_scenarios(
            registry_dir,
            name,
            lifecycles,
            run_cmd,
            "[scenarios.raw]\nsupported = true\nguarantees = []",
        );
    }

    fn write_mock_competitor_with_scenarios(
        registry_dir: &Path,
        name: &str,
        lifecycles: &[&str],
        run_cmd: &[String],
        scenarios_toml: &str,
    ) {
        let comp_dir = registry_dir.join(name);
        std::fs::create_dir_all(&comp_dir).expect("create mock competitor dir");
        let lifecycles_toml = lifecycles
            .iter()
            .map(|l| format!("\"{l}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let run_cmd_toml = run_cmd
            .iter()
            .map(|arg| serde_json::to_string(arg).expect("quote arg"))
            .collect::<Vec<_>>()
            .join(", ");
        let manifest = format!(
            r#"name = "{name}"
display_name = "Mock {name}"
ecosystem = "rust"
tier = "core"
version = "0.0.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.test"
lifecycles = [{lifecycles_toml}]

[build_cmd]
default = []

[run_cmd]
default = [{run_cmd_toml}]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

{scenarios_toml}
"#
        );
        std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
    }

    #[test]
    fn compare_forwards_assigned_tool_cores_to_cold_adapter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-cold", &["cold"], &[exe]);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "mock-cold", "raw", 1, 4447);
        req.allow_dev_slot = false;
        req.allow_invalidated_artifact = false;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare.lock"));

        let report =
            run_competitive_campaign_with_backend(&req, &backend).expect("strict compare succeeds");
        let assigned = report
            .host
            .core_assignment
            .as_ref()
            .expect("strict-exclusive plans disjoint core assignment");
        assert!(
            !assigned.tool_cores.is_empty(),
            "tool_cores must be non-empty"
        );
        let recorded = backend.recorded_cores();
        assert!(!recorded.is_empty(), "cold workload must run");
        for cores in &recorded {
            assert_eq!(
                cores, &assigned.tool_cores,
                "cold adapter must receive session.core_assignment.tool_cores"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compare_forwards_assigned_tool_cores_to_warm_adapter() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let affinity_file = dir.path().join("warm-affinity.txt");
        let script = dir.path().join("warm-adapter.sh");
        let body = format!(
            "#!/bin/sh\n\
echo '{{\"type\":\"ready\",\"protocol\":1}}'\n\
while IFS= read -r line; do\n\
  case \"$line\" in\n\
    *'\"type\":\"quit\"'*) exit 0 ;;\n\
    *'\"type\":\"run\"'*)\n\
      grep '^Cpus_allowed_list:' /proc/self/status > \"{}\" || true\n\
      id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
      printf '{{\"type\":\"done\",\"id\":\"%s\",\"result\":{{\"ok\":true,\"pages_fetched\":1,\"items\":[],\"browser_launched\":false,\"elapsed_ms\":1.0}}}}\\n' \"$id\"\n\
      ;;\n\
  esac\n\
done\n",
            affinity_file.display()
        );
        std::fs::write(&script, body).expect("write warm script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");

        write_mock_competitor(
            &registry,
            "mock-warm",
            &["warm"],
            &[script.to_string_lossy().into_owned()],
        );

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "mock-warm", "raw", 1, 4447);
        req.allow_dev_slot = true;
        // Pick two distinct physical cores so SMT sibling deduplication gives both
        // Proving ground and tool distinct physical cores.
        let (pg_core, tool_core) = discover_host_topology()
            .filter(|topo| topo.physical_cores.len() >= 2)
            .map_or((0, 1), |topo| {
                (
                    topo.physical_cores[0].primary_cpu,
                    topo.physical_cores[1].primary_cpu,
                )
            });
        req.quiet_cores = vec![pg_core, tool_core];
        req.allow_invalidated_artifact = false;
        req.lifecycle = LifecycleKind::Warm;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-warm.lock"));

        let report =
            run_competitive_campaign_with_backend(&req, &backend).expect("warm compare succeeds");
        let assigned = report
            .host
            .core_assignment
            .as_ref()
            .expect("dev-isolated with quiet_cores plans disjoint core assignment");
        assert_eq!(assigned.proving_ground_cores, vec![pg_core]);
        assert_eq!(assigned.tool_cores, vec![tool_core]);
        let affinity = std::fs::read_to_string(&affinity_file).expect("read warm affinity");
        let allowed = affinity
            .split_once(':')
            .map(|(_, v)| v.trim())
            .unwrap_or_default();
        assert_eq!(
            allowed,
            tool_core.to_string(),
            "warm adapter process must be pinned to assigned tool core {tool_core}, got `{affinity}`"
        );
    }

    #[test]
    fn compare_invokes_evaluate_block_start_at_each_block_boundary_and_fails_closed_on_breach() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-cold", &["cold"], &[exe]);

        let mut noisy = MockCompareBackend::quiet_probe();
        noisy.reserved_cores_idle_percent = Some(30.0);
        // Probe 0: open_host_session (quiet)
        // Probe 1: block 0 start (quiet)
        // Probe 2: block 0 post-block (quiet)
        // Probe 3: block 1 start (noisy -> QuietWindowExpired)
        let backend = MockCompareBackend::new(vec![
            MockCompareBackend::quiet_probe(),
            MockCompareBackend::quiet_probe(),
            MockCompareBackend::quiet_probe(),
            noisy,
        ]);
        let mut req = test_compare_request(default_workspace_root(), "mock-cold", "raw", 1, 4447);
        req.blocks = 2;
        req.allow_dev_slot = true;
        req.quiet_cores = vec![0, 1];
        req.allow_invalidated_artifact = false;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-block-start.lock"));

        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("noisy block-1 boundary must fail closed");
        assert!(
            matches!(
                err,
                MicroError::Host(crate::types::HostError::QuietWindowExpired { .. })
            ),
            "expected QuietWindowExpired on noisy block 1 start, got {err:?}"
        );
        assert_eq!(
            backend.recorded_cores().len(),
            1,
            "block 1 must not execute after block-start quiet breach"
        );
    }

    #[test]
    fn compare_detects_mid_block_breach_and_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-a", &["cold"], std::slice::from_ref(&exe));
        write_mock_competitor(&registry, "mock-b", &["cold"], &[exe]);

        let mut noisy = MockCompareBackend::quiet_probe();
        noisy.cpu_idle_percent = Some(25.0);
        noisy.disk_busy_percent = Some(55.0);
        // Probe 0: open_host_session (quiet)
        // Probe 1: block 0 start (quiet)
        // Probe 2: mid-block after arm 0 (noisy -> InvalidatedHost)
        let backend = MockCompareBackend::new(vec![
            MockCompareBackend::quiet_probe(),
            MockCompareBackend::quiet_probe(),
            noisy,
        ]);
        let mut req = test_compare_request(default_workspace_root(), "mock-a", "raw", 1, 4447);
        req.competitors = vec!["mock-a".to_owned(), "mock-b".to_owned()];
        req.blocks = 2;
        req.allow_dev_slot = false;
        req.allow_invalidated_artifact = false;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-mid-block-fail.lock"));

        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("mid-block host breach must fail closed");
        assert!(
            matches!(
                err,
                MicroError::Host(crate::types::HostError::InvalidatedHost { .. })
            ),
            "expected InvalidatedHost on mid-block breach, got {err:?}"
        );
        assert_eq!(
            backend.recorded_cores().len(),
            1,
            "second arm and subsequent blocks must not execute after fail-closed mid-block breach"
        );
    }

    #[test]
    fn compare_stamps_invalidated_host_and_non_publishable_on_mid_block_breach_when_allowed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-a", &["cold"], std::slice::from_ref(&exe));
        write_mock_competitor(&registry, "mock-b", &["cold"], &[exe]);

        let mut noisy = MockCompareBackend::quiet_probe();
        noisy.cpu_idle_percent = Some(25.0);
        // Probe 0: session open (quiet)
        // Probe 1: cell 0 block 0 start (quiet)
        // Probe 2: cell 0 block 0 mid-block (noisy!)
        // Probe 3+: quiet
        let backend = MockCompareBackend::new(vec![
            MockCompareBackend::quiet_probe(),
            MockCompareBackend::quiet_probe(),
            noisy,
            MockCompareBackend::quiet_probe(),
        ]);
        let ndjson_path = dir.path().join("trials.ndjson");
        let mut req = test_compare_request(default_workspace_root(), "mock-a", "raw", 1, 4447);
        req.competitors = vec!["mock-a".to_owned(), "mock-b".to_owned()];
        req.blocks = 2;
        req.allow_dev_slot = false;
        req.allow_invalidated_artifact = true;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-mid-block-allowed.lock"));
        req.ndjson_out = Some(ndjson_path.clone());

        let report = run_competitive_campaign_with_backend(&req, &backend)
            .expect("allowed invalidated artifact must emit non-publishable report");
        assert!(
            !report.publishable,
            "breached report must not be publishable"
        );
        assert_eq!(
            report.host.host_status,
            Some(crate::types::HostFailureStatus::InvalidatedHost)
        );
        assert!(!report.host.is_publishable());

        let raw = std::fs::read_to_string(&ndjson_path).expect("read ndjson");
        let records = parse_ndjson(&raw).expect("parse ndjson");
        let first_cell_b0: Vec<&Layer3TrialRecord> = records
            .iter()
            .filter(|r| {
                r.key.compile_axis == CompileAxis::Base
                    && r.key.guarantee_axis == GuaranteeAxis::Matched
                    && r.key.block == 0
            })
            .collect();
        assert_eq!(first_cell_b0.len(), 2);
        for rec in &first_cell_b0 {
            assert!(
                matches!(rec.invalidation, InvalidationState::InvalidatedHost { .. }),
                "both arms of breached block 0 must be stamped InvalidatedHost, got {:?}",
                rec.invalidation
            );
        }
        let first_cell_b1: Vec<&Layer3TrialRecord> = records
            .iter()
            .filter(|r| {
                r.key.compile_axis == CompileAxis::Base
                    && r.key.guarantee_axis == GuaranteeAxis::Matched
                    && r.key.block == 1
            })
            .collect();
        assert_eq!(first_cell_b1.len(), 2);
        for rec in &first_cell_b1 {
            assert_eq!(rec.invalidation, InvalidationState::Valid);
        }
        assert!(
            report
                .views
                .iter()
                .any(|v| matches!(v.invalidation, InvalidationState::InvalidatedHost { .. })),
            "derived views must carry InvalidatedHost from breached block"
        );
    }

    #[test]
    fn evaluate_network_shaper_invalidation_detects_out_of_tolerance_and_mismatches() {
        let unshaped = serde_json::json!({ "profile": "none" });
        assert_eq!(
            evaluate_network_shaper_invalidation(
                NetworkLatencyProfile::None,
                NetworkShaperMode::None,
                Some(&unshaped),
            ),
            None
        );

        let calibrated_ok = serde_json::json!({
            "profile": "rtt-20",
            "round_trip_microseconds": 20_000,
            "loss_percent": 0,
            "shaper": "proxy",
            "calibration": {
                "round_trip_microseconds": 20_000,
                "samples": 50,
                "shaped_median_microseconds": 20_200,
                "shaped_p95_microseconds": 20_800,
                "direct_median_microseconds": 100,
                "added_median_microseconds": 20_100,
                "within_tolerance": true
            },
            "time_metrics": "available"
        });
        assert_eq!(
            evaluate_network_shaper_invalidation(
                NetworkLatencyProfile::Rtt20,
                NetworkShaperMode::ProvingGroundUserSpace,
                Some(&calibrated_ok),
            ),
            None
        );

        let out_of_tolerance = serde_json::json!({
            "profile": "rtt-20",
            "round_trip_microseconds": 20_000,
            "loss_percent": 0,
            "shaper": "proxy",
            "calibration": {
                "round_trip_microseconds": 20_000,
                "samples": 50,
                "shaped_median_microseconds": 35_000,
                "shaped_p95_microseconds": 38_000,
                "direct_median_microseconds": 100,
                "added_median_microseconds": 34_900,
                "within_tolerance": false
            },
            "time_metrics": "unavailable"
        });
        let reason = evaluate_network_shaper_invalidation(
            NetworkLatencyProfile::Rtt20,
            NetworkShaperMode::ProvingGroundUserSpace,
            Some(&out_of_tolerance),
        )
        .expect("out-of-tolerance shaper calibration must invalidate");
        assert!(
            reason.contains("rtt-20") && reason.contains("unavailable"),
            "unexpected reason: {reason}"
        );

        let shaper_mismatch = evaluate_network_shaper_invalidation(
            NetworkLatencyProfile::Rtt20,
            NetworkShaperMode::KernelTcNetem,
            Some(&calibrated_ok),
        )
        .expect("netem vs proxy mismatch must invalidate");
        assert!(
            shaper_mismatch.contains("netem") && shaper_mismatch.contains("proxy"),
            "unexpected mismatch reason: {shaper_mismatch}"
        );

        assert!(
            evaluate_network_shaper_invalidation(
                NetworkLatencyProfile::Rtt20,
                NetworkShaperMode::ProvingGroundUserSpace,
                None,
            )
            .is_some(),
            "missing network report on shaped profile must invalidate"
        );
    }

    #[cfg(unix)]
    fn spawn_stub_proving_ground(
        dir: &Path,
        network_payload: &serde_json::Value,
    ) -> (
        PathBuf,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt as _;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub pg");
        let addr = listener.local_addr().expect("local addr");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = std::sync::Arc::clone(&stop);
        listener.set_nonblocking(true).expect("nonblocking");
        let server_thread = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req_head = String::from_utf8_lossy(&buf[..n]);
                        let resp = if req_head.starts_with("POST /observations/reset") {
                            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_owned()
                        } else {
                            let body = r#"{"requests":[]}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        };
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let serve_line = serde_json::json!({
            "address": addr.to_string(),
            "version": "0.0.0+test",
            "seed": 4447,
            "hosts": ["realistic.localhost"],
            "certificate_authority": "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n",
            "proxies": {},
            "proxy_credentials": { "username": "u", "password": "p" },
            "dns": "127.0.0.1:0",
            "target": "127.0.0.1:0",
            "udp": "127.0.0.1:0",
            "chain": "127.0.0.1:0",
            "facilitator": "127.0.0.1:0",
            "chain_accounts": {
                "chain_id": 31337,
                "network": "eip155:31337",
                "token": "0x0",
                "permit2": "0x0",
                "payer_address": "0x0",
                "payer_key": "0x0",
                "payee_address": "0x0"
            },
            "network": network_payload
        });
        let fake_pg = dir.join("fake-proving-ground.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\nsleep 30\n",
            serde_json::to_string(&serve_line).expect("serialize serve line")
        );
        std::fs::write(&fake_pg, script).expect("write fake pg");
        let mut perms = std::fs::metadata(&fake_pg).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_pg, perms).expect("chmod");
        (fake_pg, stop, server_thread)
    }

    #[cfg(unix)]
    #[test]
    fn compare_propagates_network_shaper_invalidation_to_trial_records_and_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-cold", &["cold"], &[exe]);

        let (fake_pg, stop, server_thread) = spawn_stub_proving_ground(
            dir.path(),
            &serde_json::json!({
                "profile": "rtt-20",
                "round_trip_microseconds": 20_000,
                "loss_percent": 0,
                "shaper": "proxy",
                "calibration": {
                    "round_trip_microseconds": 20_000,
                    "samples": 50,
                    "shaped_median_microseconds": 35_000,
                    "shaped_p95_microseconds": 38_000,
                    "direct_median_microseconds": 100,
                    "added_median_microseconds": 34_900,
                    "within_tolerance": false
                },
                "time_metrics": "unavailable"
            }),
        );

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "mock-cold", "raw", 1, 4447);
        // Proxy shaper runs in DevIsolated (StrictExclusive WAN requires kernel veth/IFB).
        req.allow_dev_slot = true;
        let (pg_core, tool_core) = discover_host_topology()
            .filter(|topo| topo.physical_cores.len() >= 2)
            .map_or((0, 1), |topo| {
                (
                    topo.physical_cores[0].primary_cpu,
                    topo.physical_cores[1].primary_cpu,
                )
            });
        req.quiet_cores = vec![pg_core, tool_core];
        req.allow_invalidated_artifact = false;
        req.network_profile = NetworkLatencyProfile::Rtt20;
        req.netem = false;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.proving_ground_bin = Some(fake_pg);
        req.lock_path = Some(dir.path().join("compare-net-fail.lock"));

        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("out-of-tolerance network shaper must fail closed");
        let err_text = err.to_string();
        assert!(
            err_text.contains("invalidated_network") && err_text.contains("tolerance"),
            "expected invalidated_network tolerance error, got {err_text}"
        );

        let ndjson_path = dir.path().join("net-invalidated.ndjson");
        req.allow_invalidated_artifact = true;
        req.ndjson_out = Some(ndjson_path.clone());
        req.lock_path = Some(dir.path().join("compare-net-allow.lock"));

        let report = run_competitive_campaign_with_backend(&req, &backend)
            .expect("allowed invalidated artifact records InvalidatedNetwork");
        assert!(
            !report.publishable,
            "network-invalidated report must not be publishable"
        );
        let raw = std::fs::read_to_string(&ndjson_path).expect("read ndjson");
        let records = parse_ndjson(&raw).expect("parse ndjson");
        assert_ne!(records.len(), 0);
        for rec in &records {
            assert!(
                matches!(
                    rec.invalidation,
                    InvalidationState::InvalidatedNetwork { .. }
                ),
                "every trial record must carry InvalidatedNetwork, got {:?}",
                rec.invalidation
            );
        }
        assert!(
            report
                .views
                .iter()
                .all(|v| matches!(v.invalidation, InvalidationState::InvalidatedNetwork { .. })),
            "every derived view must propagate InvalidatedNetwork"
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server_thread.join();
    }

    #[test]
    fn count_observed_200_requests_handles_benchmark_counters_for_all_scenarios() {
        let obs = serde_json::json!({
            "mode": "benchmark_counters",
            "hosts": {
                "realistic.localhost": {
                    "requests": 1_005,
                    "case_requests": 1_000,
                    "statuses": { "200": 1_001, "404": 4 }
                },
                "rendered.localhost": {
                    "requests": 1_000,
                    "case_requests": 1_000,
                    "statuses": { "200": 995, "500": 5 }
                },
                "polite-1.localhost": {
                    "requests": 502,
                    "case_requests": 500,
                    "statuses": { "200": 501 }
                },
                "polite-2.localhost": {
                    "requests": 500,
                    "case_requests": 500,
                    "statuses": { "200": 500 }
                },
                "page-load.test": {
                    "requests": 10,
                    "case_requests": 8,
                    "statuses": { "200": 9 }
                },
                "click.actionability.test": {
                    "requests": 4,
                    "case_requests": 4,
                    "statuses": { "200": 4 }
                },
                "unrelated.localhost": {
                    "requests": 999,
                    "case_requests": 999,
                    "statuses": { "200": 999 }
                }
            }
        });
        assert_eq!(count_observed_200_requests("raw", Some(&obs)), 1_000);
        assert_eq!(count_observed_200_requests("rendered", Some(&obs)), 995);
        assert_eq!(count_observed_200_requests("polite", Some(&obs)), 1_000);
        assert_eq!(count_observed_200_requests("browser", Some(&obs)), 8);
        assert_eq!(count_observed_200_requests("collie", Some(&obs)), 4);
    }

    fn synthetic_view(
        cell: &TargetsCell,
        arm: &str,
        throughput: f64,
        peak_memory: Metric<u64>,
        invalidation: InvalidationState,
    ) -> CellThreePlusOneViews {
        CellThreePlusOneViews {
            campaign: "targets-test".to_owned(),
            host_hard_hash: "sha256:test".to_owned(),
            family: cell.family.clone(),
            product: arm.to_owned(),
            lifecycle: LifecycleKind::Warm,
            workload_digest: format!("digest-{}", cell.family),
            workload_size: Some(cell.site_pages),
            compile_axis: cell.compile_axis,
            guarantee_axis: cell.guarantee_axis,
            settings_profile: Some(cell.guarantee_axis.label().to_owned()),
            allocator: None,
            concurrency: cell.concurrency,
            network_profile: cell.network_profile,
            arm: arm.to_owned(),
            blocks_total: 1,
            blocks_completed: 1,
            completion_rate: 1.0,
            feasibility: crate::views::FeasibilityStatus::MeetsFloor,
            invalidation,
            rate_card_version: "goodfetch-rate-card.v1".to_owned(),
            view1_raw: crate::views::RawView {
                throughput_verified_per_sec: throughput,
                harmonic_mean_rate_per_sec: Some(throughput),
                true_window_seconds: 1.0,
                verified_results: 10,
                false_success_count: 0,
                latency_quantiles: None,
            },
            view2_per_verified: crate::views::PerVerifiedView {
                wall_ms_per_verified: Some(100.0),
                cpu_seconds_per_verified: Some(0.01),
                ram_gb_seconds_per_verified: Some(0.001),
                peak_memory_bytes: peak_memory.clone(),
                peak_sum_pss_bytes: peak_memory,
                cgroup_peak_bytes: Metric::NotApplicable,
                max_child_rss_bytes: Metric::NotApplicable,
                idle_memory_bytes: Metric::NotApplicable,
            },
            view3_dedicated_host: crate::views::DedicatedHostView {
                dedicated_host_seconds: 1.0,
                usd_per_1k_verified: crate::views::CostValue::unknown(),
            },
            view4_compute_density: crate::views::ComputeDensityView {
                cpu_seconds_per_1k_verified: Some(10.0),
                ram_gb_seconds_per_1k_verified: Some(1.0),
                usd_per_1k_verified: crate::views::CostValue::unknown(),
            },
            external_service_charges: crate::views::ExternalServiceChargesView::not_applicable(),
            mean_extraction_f1: None,
            mean_extraction_rouge_lsum: None,
            antibot_w8: None,
        }
    }

    #[test]
    fn compute_targets_summary_binds_throughput_and_peak_memory_to_one_named_cell() {
        let mib = 1024 * 1024;
        let cell = TargetsCell {
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            network_profile: NetworkLatencyProfile::None,
            site_pages: 10,
            concurrency: 4,
        };
        let other_axis = TargetsCell {
            compile_axis: CompileAxis::Base,
            concurrency: 16,
            ..cell.clone()
        };
        let other_family = TargetsCell {
            family: "polite".to_owned(),
            ..cell.clone()
        };
        let views = vec![
            synthetic_view(
                &cell,
                "foxhound",
                120.0,
                Metric::Measured(30 * mib),
                InvalidationState::Valid,
            ),
            synthetic_view(
                &cell,
                "spider",
                100.0,
                Metric::Measured(25 * mib),
                InvalidationState::Valid,
            ),
            // Distractor cells with higher throughput & peak memory that MUST be ignored.
            synthetic_view(
                &other_axis,
                "foxhound",
                999.0,
                Metric::Measured(80 * mib),
                InvalidationState::Valid,
            ),
            synthetic_view(
                &other_family,
                "spider",
                888.0,
                Metric::Measured(90 * mib),
                InvalidationState::Valid,
            ),
        ];

        let summary = compute_targets_summary(&views, &cell);
        assert_eq!(summary.cell, cell);
        assert_eq!(summary.foxhound_pages_per_sec, Metric::Measured(120.0));
        assert_eq!(
            summary.foxhound_peak_memory_bytes,
            Metric::Measured(30 * mib)
        );
        assert_eq!(summary.spider_pages_per_sec, Metric::Measured(100.0));
        assert_eq!(summary.spider_peak_memory_bytes, Metric::Measured(25 * mib));
        assert_eq!(
            summary.spider_size_points,
            vec![TargetsSizePoint {
                site_pages: 10,
                concurrency: 4,
                spider_peak_memory_bytes: Metric::Measured(25 * mib),
            }]
        );

        // Invalidated target cell must not leak figures from another cell.
        let invalidated_views = vec![
            synthetic_view(
                &cell,
                "foxhound",
                120.0,
                Metric::Measured(30 * mib),
                InvalidationState::InvalidatedHost {
                    reason: "cpu busy".to_owned(),
                },
            ),
            synthetic_view(
                &cell,
                "spider",
                100.0,
                Metric::Denied,
                InvalidationState::Valid,
            ),
        ];
        let inv_summary = compute_targets_summary(&invalidated_views, &cell);
        assert_eq!(
            inv_summary.foxhound_pages_per_sec,
            Metric::Missing(MissingReason::NoSamplesCollected {})
        );
        assert_eq!(inv_summary.spider_peak_memory_bytes, Metric::Denied);
        assert_eq!(inv_summary.spider_size_points, Vec::new());
    }

    const COMPETITIVE_REPORT: &str =
        include_str!("../../test-support/fixtures/competitive-report.json");

    #[rstest::rstest]
    #[case::report("", "unexpected_top")]
    #[case::summary("/targets_summary", "extra_field")]
    #[case::cell("/targets_summary/cell", "bogus")]
    #[case::metric("/targets_summary/foxhound_pages_per_sec", "extra")]
    #[case::size_point("/targets_summary/spider_size_points/0", "bogus")]
    #[case::warmup("", "warmup_iterations_configured")]
    fn competitive_report_rejects_unknown_fields_and_invalid_warmup(
        #[case] object: &str,
        #[case] field: &str,
    ) {
        let mut report: serde_json::Value = serde_json::from_str(COMPETITIVE_REPORT).unwrap();
        report.pointer_mut(object).unwrap()[field] = serde_json::json!("two");

        assert!(serde_json::from_value::<CompetitiveReport>(report).is_err());
    }

    #[rstest::rstest]
    #[case::partial_extra(serde_json::json!({"status": "partial", "data": {"value": 120.0, "reason": "coverage", "extra": 1}}))]
    #[case::partial_missing_reason(serde_json::json!({"status": "partial", "data": {"value": 120.0}}))]
    #[case::missing_extra(serde_json::json!({"status": "missing", "data": {"reason": "source_unavailable", "detail": "offline", "extra": 1}}))]
    #[case::missing_detail(serde_json::json!({"status": "missing", "data": {"reason": "source_unavailable"}}))]
    #[case::unexpected_detail(serde_json::json!({"status": "missing", "data": {"reason": "not_instrumented", "detail": "unknown"}}))]
    #[case::unexpected_exited_detail(serde_json::json!({"status": "missing", "data": {"reason": "process_exited_before_sample", "detail": "unknown"}}))]
    #[case::unexpected_no_samples_detail(serde_json::json!({"status": "missing", "data": {"reason": "no_samples_collected", "detail": "unknown"}}))]
    fn competitive_report_requires_the_complete_tagged_metric(#[case] metric: serde_json::Value) {
        let mut report: serde_json::Value = serde_json::from_str(COMPETITIVE_REPORT).unwrap();
        report["targets_summary"]["foxhound_pages_per_sec"] = metric;

        assert!(serde_json::from_value::<CompetitiveReport>(report).is_err());
    }

    #[rstest::rstest]
    #[case::uninstrumented("not_instrumented")]
    #[case::exited("process_exited_before_sample")]
    #[case::no_samples("no_samples_collected")]
    fn missing_metrics_with_no_detail_round_trip_the_reason_alone(#[case] reason: &str) {
        let mut report: serde_json::Value = serde_json::from_str(COMPETITIVE_REPORT).unwrap();
        let metric = serde_json::json!({"status": "missing", "data": {"reason": reason}});
        report["targets_summary"]["foxhound_pages_per_sec"] = metric.clone();

        let parsed: CompetitiveReport = serde_json::from_value(report).unwrap();

        assert_eq!(
            serde_json::to_value(parsed).unwrap()["targets_summary"]["foxhound_pages_per_sec"],
            metric
        );
    }

    #[test]
    fn targets_summary_round_trips_tagged_metrics_and_cell_parameters() {
        let mib = 1024 * 1024;
        let cell = TargetsCell {
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            network_profile: NetworkLatencyProfile::None,
            site_pages: 10,
            concurrency: 4,
        };
        let views = vec![
            synthetic_view(
                &cell,
                "foxhound",
                120.0,
                Metric::Measured(30 * mib),
                InvalidationState::Valid,
            ),
            synthetic_view(
                &cell,
                "spider",
                100.0,
                Metric::Measured(25 * mib),
                InvalidationState::Valid,
            ),
        ];
        let summary = compute_targets_summary(&views, &cell);
        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            campaign: "targets-roundtrip".to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host: crate::identity::tests::sample_identity(),
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card: ComputeRateCard::default_public(),
            views,
            standings: Vec::new(),
            claims_manifest: Some(ClaimsManifest::default()),
            unsupported_rivals: vec![UnsupportedRivalRecord {
                rival: "fixture".to_owned(),
                display_name: "Fixture".to_owned(),
                family: cell.family.clone(),
                compile_axis: cell.compile_axis,
                guarantee_axis: cell.guarantee_axis,
                reason: "Unsupported workload".to_owned(),
            }],
            defaults_settlement: Some(
                crate::witness::rendered::DefaultsSettlementVerdict::EligibleToSettle,
            ),
            marginal_callgrind: Vec::new(),
            targets_summary: summary,
            collie_scenario: None,
            site_ledger: Some(crate::witness::site_ledger::SiteLedgerReport::new(
                Vec::new(),
            )),
            total_trial_records: 2,
            warmup_iterations_configured: 0,
            warmup_iterations_discarded: 0,
        };
        let encoded = serde_json::to_value(&report).expect("serialize CompetitiveReport");
        // xtask consumes this same report without linking the benchmark harness.
        assert_eq!(
            encoded,
            serde_json::from_str::<serde_json::Value>(COMPETITIVE_REPORT).unwrap(),
            "Current benchmark report\n{encoded:#}"
        );
        assert_eq!(encoded["schema_version"], COMPETITIVE_REPORT_SCHEMA_VERSION);
        assert_eq!(encoded["targets_summary"]["cell"]["site_pages"], 10);
        assert_eq!(encoded["targets_summary"]["cell"]["concurrency"], 4);
        assert_eq!(
            encoded["targets_summary"]["foxhound_pages_per_sec"],
            serde_json::json!({ "status": "measured", "data": 120.0 })
        );
        assert_eq!(
            encoded["targets_summary"]["spider_size_points"][0],
            serde_json::json!({
                "site_pages": 10,
                "concurrency": 4,
                "spider_peak_memory_bytes": { "status": "measured", "data": 25 * mib }
            })
        );
        let decoded: CompetitiveReport =
            serde_json::from_value(encoded).expect("round-trip CompetitiveReport");
        assert_eq!(decoded.targets_summary.cell, cell);
    }

    fn sample_extraction_answers_and_obs()
    -> (goodfetch_test_support::ArticleAnswers, serde_json::Value) {
        let answers = goodfetch_test_support::ArticleAnswers {
            pages: vec![
                goodfetch_test_support::ArticleAnswer {
                    path: "/sites/2/1".to_owned(),
                    title: "Oak Bench & Co.".to_owned(),
                    paragraphs: vec![
                        "Oak Bench is piece number 1 of the catalogue. Brass hinges hold the lid square across every season. Cedar rails resist damp along the boathouse wall. Each plank is planned flat before oiling.".to_owned(),
                        "Harbour crews stack spare oars beside the dry loft. Fresh hemp line dries faster on slatted racks. Painted markers show the draft at every slipway. Morning fog clears quickly once the wind turns.".to_owned(),
                        "Toolboxes remain latched while the launch crosses the chop. Iron cleats bolt cleanly through oak gunwales. Spare lanterns hang dry beneath the forward thwart. Canvas covers shed rain before it pools.".to_owned(),
                    ],
                    id: "S-0000001".to_owned(),
                    name: "Oak Bench".to_owned(),
                    children: Vec::new(),
                },
                goodfetch_test_support::ArticleAnswer {
                    path: "/sites/2/2".to_owned(),
                    title: "Pine Crate".to_owned(),
                    paragraphs: vec![
                        "Pine Crate is piece number 2 of the catalogue. Galvanized corners brace the sides against heavy cargo. Rope handles knot cleanly through beveled slots. Stenciled numbers remain legible in salt spray.".to_owned(),
                        "Dockside carts roll smoothly over dressed granite flags. Iron rings secure the mooring lines at low water. Weather vanes swing east ahead of clear afternoons. Tallow coats the sheaves before autumn gales.".to_owned(),
                        "Tide tables stay pinned inside the harbour master office. Copper nails resist corrosion in damp timber joints. Wooden wedges lock the hatch boards tight overnight. Clean ballast stones sit level along the bilge.".to_owned(),
                    ],
                    id: "S-0000002".to_owned(),
                    name: "Pine Crate".to_owned(),
                    children: Vec::new(),
                },
            ],
            home: goodfetch_test_support::ArticleLink {
                path: "/sites/2/1".to_owned(),
                name: "Home".to_owned(),
            },
            boilerplate: vec!["Tidewater Supply masthead".to_owned()],
            ad: "Sponsored offer from Harbourline Freight".to_owned(),
        };
        let obs = serde_json::json!({
            "requests": [
                test_observed_request(0, "article.localhost", "/sites/2/1", 200),
                test_observed_request(1, "article.localhost", "/sites/2/2", 200)
            ]
        });
        (answers, obs)
    }

    fn test_observed_request(seq: u64, host: &str, target: &str, status: u16) -> serde_json::Value {
        serde_json::json!({
            "sequence": seq,
            "connection": 0,
            "task": null,
            "host": host,
            "protocol": "http/1.1",
            "kind": "request",
            "method": "GET",
            "target": target,
            "pseudo_header_order": null,
            "headers": [],
            "cookies": [],
            "message_signature": null,
            "tls": null,
            "http2": null,
            "status": status,
            "timing": {
                "arrived_microseconds": seq * 100,
                "answered_microseconds": seq * 100 + 10
            },
            "bytes": {},
            "body": {}
        })
    }

    fn make_extraction_exec(items: Vec<crate::adapter::AdapterItem>) -> AdapterTrialExecution {
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.25,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: 2,
                items,
                browser_launched: false,
                elapsed_ms: 250.0,
                collie_actions: None,
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: None,
        }
    }

    fn article_test_spec(scenario: &str, extract_main_content: bool) -> AdapterTrialSpec {
        AdapterTrialSpec {
            scenario: scenario.to_owned(),
            seed_url: "http://article.localhost:8080/sites/2/1".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 2,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: false,
            extract_main_content,
            timeout_ms: 10_000,
            extra: BTreeMap::new(),
        }
    }

    fn build_extraction_test_record(
        items: Vec<crate::adapter::AdapterItem>,
        answers: Option<&goodfetch_test_support::ArticleAnswers>,
        obs: &serde_json::Value,
        attempt_id: &str,
    ) -> Layer3TrialRecord {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let req = test_compare_request(ws, "foxhound", "extraction", 2, 4725);
        let host = test_host_identity();
        let spec = article_test_spec("extraction", true);
        build_trial_record(
            &req,
            "abc123",
            &host,
            &comp,
            "foxhound",
            "extraction",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            attempt_id,
            &spec,
            &make_extraction_exec(items),
            Some(obs),
            answers,
            &InvalidationState::Valid,
        )
    }

    #[test]
    fn build_trial_record_extraction_oracle_rejects_title_only_and_accepts_full_body() {
        let (answers, obs) = sample_extraction_answers_and_obs();

        let title_only_items: Vec<crate::adapter::AdapterItem> = answers
            .pages
            .iter()
            .map(|ans| crate::adapter::AdapterItem {
                url: format!("http://article.localhost:8080{}", ans.path),
                status: 200,
                title: Some(ans.title.clone()),
                main_text: Some(ans.title.clone()),
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: ans.title.len() as u64,
            })
            .collect();
        let title_rec =
            build_extraction_test_record(title_only_items, Some(&answers), &obs, "att-title-only");
        assert!(!title_rec.oracle_ok);
        assert!(!title_rec.same_work_ok);
        assert_eq!(title_rec.verified_results, 0);
        assert_eq!(title_rec.false_success_count, 2);
        assert!(title_rec.is_failed_or_disqualified());
        assert!(
            title_rec
                .extraction_f1
                .is_some_and(|f1| f1 < crate::extraction::MIN_ARTICLE_EXTRACTION_F1)
        );
        assert!(
            title_rec
                .extraction_rouge_lsum
                .is_some_and(|r| r < crate::extraction::MIN_ARTICLE_EXTRACTION_F1)
        );
        assert!(
            title_rec
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("extraction oracle") && r.contains("0/2"))
        );

        let full_body_items = full_body_items_from_answers(&answers);
        let full_rec = build_extraction_test_record(
            full_body_items.clone(),
            Some(&answers),
            &obs,
            "att-full-body",
        );
        assert!(full_rec.oracle_ok);
        assert!(full_rec.same_work_ok);
        assert_eq!(full_rec.verified_results, 2);
        assert_eq!(full_rec.false_success_count, 0);
        assert!(!full_rec.is_failed_or_disqualified());
        assert_eq!(full_rec.failed_reason, None);
        assert!(
            full_rec
                .extraction_f1
                .is_some_and(|f1| (f1 - 1.0).abs() < 1e-9)
        );
        assert!(
            full_rec
                .extraction_rouge_lsum
                .is_some_and(|r| (r - 1.0).abs() < 1e-9)
        );

        let missing_answers =
            build_extraction_test_record(full_body_items, None, &obs, "att-missing-answers");
        assert!(!missing_answers.oracle_ok);
        assert!(!missing_answers.same_work_ok);
        assert_eq!(missing_answers.verified_results, 0);
        assert!(
            missing_answers
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("/article-answers"))
        );
    }

    fn full_body_items_from_answers(
        answers: &goodfetch_test_support::ArticleAnswers,
    ) -> Vec<crate::adapter::AdapterItem> {
        answers
            .pages
            .iter()
            .map(|ans| {
                let body = ans.paragraphs.join("\n\n");
                let bytes = body.len() as u64;
                crate::adapter::AdapterItem {
                    url: format!("http://article.localhost:8080{}", ans.path),
                    status: 200,
                    title: Some(ans.title.clone()),
                    main_text: Some(body),
                    format: Some("text".to_owned()),
                    fields: None,
                    script_marker: None,
                    rendered_page: None,
                    bytes,
                }
            })
            .collect()
    }

    #[test]
    fn build_trial_record_extraction_oracle_rejects_duplicates_and_missing() {
        let (answers, obs) = sample_extraction_answers_and_obs();
        let full_body_items = full_body_items_from_answers(&answers);

        // Duplicate hiding a missing article while preserving total item count (2) must fail!
        let dup_hides_missing = vec![full_body_items[0].clone(), full_body_items[0].clone()];
        let dup_rec = build_extraction_test_record(
            dup_hides_missing,
            Some(&answers),
            &obs,
            "att-dup-hides-missing",
        );
        assert!(!dup_rec.oracle_ok);
        assert!(!dup_rec.same_work_ok);
        assert!(
            dup_rec
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("missing") && r.contains("duplicates")),
            "expected missing + duplicates failure, got {:?}",
            dup_rec.failed_reason
        );

        // Extra duplicate even when every expected article is present must also fail multiplicity!
        let mut extra_dup = full_body_items;
        extra_dup.push(extra_dup[0].clone());
        let extra_dup_rec =
            build_extraction_test_record(extra_dup, Some(&answers), &obs, "att-extra-dup");
        assert!(!extra_dup_rec.oracle_ok);
        assert!(!extra_dup_rec.same_work_ok);
        assert!(
            extra_dup_rec
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("duplicates")),
            "expected duplicates failure, got {:?}",
            extra_dup_rec.failed_reason
        );
    }

    #[test]
    fn compare_empty_scenarios_defaults_include_baseline_0_browser_scenario() {
        assert_eq!(
            DEFAULT_COMPARE_SCENARIOS,
            ["raw", "polite", "extraction", "browser"]
        );
        assert_eq!(
            resolve_compare_scenarios(&[]),
            vec!["raw", "polite", "extraction", "browser"]
        );
        assert_eq!(
            resolve_compare_scenarios(&["raw".to_owned()]),
            vec!["raw".to_owned()]
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        let comp_dir = registry.join("mock-browser-and-raw");
        std::fs::create_dir_all(&comp_dir).expect("mkdir mock competitor");
        let manifest = format!(
            r#"name = "mock-browser-and-raw"
display_name = "Mock Browser and Raw"
ecosystem = "rust"
tier = "core"
version = "0.0.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.test"
lifecycles = ["cold"]

[build_cmd]
default = []

[run_cmd]
default = [{}]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[scenarios.raw]
supported = true
guarantees = []

[scenarios.browser]
supported = true
guarantees = []
"#,
            serde_json::to_string(&exe).expect("quote exe")
        );
        std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");

        let ndjson_path = dir.path().join("default-scenarios.ndjson");
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(
            default_workspace_root(),
            "mock-browser-and-raw",
            "raw",
            1,
            4725,
        );
        req.scenarios = Vec::new();
        req.allow_dev_slot = false;
        req.allow_invalidated_artifact = false;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-default-scenarios.lock"));
        req.ndjson_out = Some(ndjson_path.clone());

        let report =
            run_competitive_campaign_with_backend(&req, &backend).expect("compare succeeds");
        let families: std::collections::BTreeSet<&str> =
            report.views.iter().map(|v| v.family.as_str()).collect();
        assert!(
            families.contains("raw") && families.contains("browser"),
            "empty scenarios default must schedule both `raw` and `browser`, got {families:?}"
        );
    }

    #[test]
    fn compare_fails_closed_when_backend_cannot_resolve_canonical_chrome() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor_with_scenarios(
            &registry,
            "mock-browser-only",
            &["cold"],
            &[exe],
            "[scenarios.browser]\nsupported = true\nguarantees = []",
        );

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()])
            .with_canonical_chrome_error("pinned Chrome for Testing missing in test host");
        let mut req = test_compare_request(
            default_workspace_root(),
            "mock-browser-only",
            "browser",
            1,
            4725,
        );
        req.allow_dev_slot = false;
        req.allow_invalidated_artifact = false;
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-missing-chrome.lock"));

        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("missing canonical Chrome must fail closed");
        match err {
            MicroError::WorkerFailed { brick, detail } => {
                assert_eq!(brick, "compare");
                assert!(
                    detail.contains("pinned Chrome for Testing missing in test host"),
                    "unexpected failure detail: {detail}"
                );
            }
            other => panic!("expected MicroError::WorkerFailed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    fn write_warm_warmup_adapter_script(dir: &Path, log_file: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let script = dir.join("warm-warmup-adapter.sh");
        let body = format!(
            "#!/bin/sh\n\
count=0\n\
echo '{{\"type\":\"ready\",\"protocol\":1}}'\n\
while IFS= read -r line; do\n\
  case \"$line\" in\n\
    *'\"type\":\"quit\"'*) exit 0 ;;\n\
    *'\"type\":\"run\"'*)\n\
      count=$((count + 1))\n\
      id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
      seed=$(printf '%s' \"$line\" | sed -n 's/.*\"seed_url\":\"\\([^\"]*\\)\".*/\\1/p')\n\
      pg=$(printf '%s' \"$line\" | sed -n 's/.*\"proving_ground_addr\":\"\\([^\"]*\\)\".*/\\1/p')\n\
      printf '%s\\n' \"$id\" >> \"{}\"\n\
      if [ \"$count\" -le 2 ]; then\n\
        printf '{{\"type\":\"done\",\"id\":\"%s\",\"result\":{{\"ok\":false,\"error\":\"cold-start warmup\",\"pages_fetched\":0,\"items\":[],\"browser_launched\":false,\"elapsed_ms\":250.0}}}}\\n' \"$id\"\n\
      else\n\
        curl -sf --connect-to \"::${{pg}}\" \"$seed\" >/dev/null 2>&1 || true\n\
        printf '{{\"type\":\"done\",\"id\":\"%s\",\"result\":{{\"ok\":true,\"pages_fetched\":1,\"items\":[{{\"url\":\"%s\",\"status\":200,\"bytes\":0}}],\"browser_launched\":false,\"elapsed_ms\":1.0}}}}\\n' \"$id\" \"$seed\"\n\
      fi\n\
      ;;\n\
  esac\n\
done\n",
            log_file.display()
        );
        std::fs::write(&script, body).expect("write warm script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");
        script
    }

    #[cfg(unix)]
    #[test]
    fn compare_warm_executes_and_discards_pre_block_0_warmup_iterations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let log_file = dir.path().join("warm-invocations.log");
        let script = write_warm_warmup_adapter_script(dir.path(), &log_file);
        write_mock_competitor(
            &registry,
            "mock-warm",
            &["warm"],
            &[script.to_string_lossy().into_owned()],
        );

        let ndjson_path = dir.path().join("warm-warmup.ndjson");
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "mock-warm", "raw", 1, 4693);
        req.blocks = 2;
        req.warmup_iterations = 2;
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = true;
        req.lifecycle = LifecycleKind::Warm;
        req.registry_dir = Some(registry.clone());
        req.lock_path = Some(dir.path().join("compare-warmup.lock"));
        req.ndjson_out = Some(ndjson_path.clone());

        let report =
            run_competitive_campaign_with_backend(&req, &backend).expect("warm compare succeeds");
        let cell_count = report.axes.len();
        assert_eq!(cell_count, 3, "default 2-axis compare runs 3 cells");
        assert_eq!(report.warmup_iterations_configured, 2);
        assert_eq!(report.warmup_iterations_discarded, (cell_count * 2) as u64);
        assert_eq!(report.total_trial_records, cell_count * 2);

        let ids: Vec<String> = std::fs::read_to_string(&log_file)
            .expect("read invocation log")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(ids.len(), cell_count * 4);
        for chunk in ids.as_chunks::<4>().0 {
            assert!(chunk[0].contains("-warmup0"), "expected warmup0: {chunk:?}");
            assert!(chunk[1].contains("-warmup1"), "expected warmup1: {chunk:?}");
            assert!(chunk[2].contains("-b0"), "expected block 0: {chunk:?}");
            assert!(chunk[3].contains("-b1"), "expected block 1: {chunk:?}");
        }

        let records = parse_ndjson(&std::fs::read_to_string(&ndjson_path).expect("read ndjson"))
            .expect("parse ndjson");
        assert_eq!(records.len(), cell_count * 2);
        for pair in records.as_chunks::<2>().0 {
            assert_eq!(pair[0].key.block, 0);
            assert_eq!(pair[1].key.block, 1);
        }
        for rec in &records {
            assert!(!rec.key.attempt_id.contains("warmup"));
            assert!(
                rec.failed_reason.is_none(),
                "cold-start warmup failure must not contaminate Block 0/1: {:?}",
                rec.failed_reason
            );
        }

        // Cold lifecycle must never execute warmup iterations even when warmup_iterations > 0.
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-cold-no-warmup", &["cold"], &[exe]);
        let mut cold_req = test_compare_request(
            default_workspace_root(),
            "mock-cold-no-warmup",
            "raw",
            1,
            4693,
        );
        cold_req.blocks = 1;
        cold_req.warmup_iterations = 2;
        cold_req.lifecycle = LifecycleKind::Cold;
        cold_req.registry_dir = Some(registry);
        cold_req.lock_path = Some(dir.path().join("compare-cold-warmup.lock"));
        let cold_report = run_competitive_campaign_with_backend(&cold_req, &backend)
            .expect("cold compare succeeds");
        assert_eq!(cold_report.warmup_iterations_configured, 2);
        assert_eq!(cold_report.warmup_iterations_discarded, 0);
    }

    #[cfg(unix)]
    fn write_stub_shipped_bin(dir: &Path, name: &str, commit_sha: &str) -> PathBuf {
        let path = dir.join(name);
        let payload = serde_json::json!({
            "allocator": "mimalloc",
            "profile": "release",
            "pgo_corpus_sha256": null,
            "symbol_ordering": false,
            "target_triple": "x86_64-unknown-linux-musl",
            "commit_sha": commit_sha,
            "tree_dirty": false,
        });
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"{BUILD_INFO_JSON_FLAG}\" ]; then\n  printf '%s\\n' '{}'\n  exit 0\nfi\nexit 1\n",
            serde_json::to_string(&payload).expect("serialize build info")
        );
        // Write via a short-lived child shell so the multi-threaded test runner
        // never holds a writable fd to the executable inode across parallel forks (ETXTBSY).
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$2\" > \"$1\" && chmod 0755 \"$1\"",
                "--",
                &path.to_string_lossy(),
                &script,
            ])
            .status()
            .expect("create stub shipped bin");
        assert!(status.success(), "create stub shipped bin exited {status}");
        path
    }

    #[cfg(unix)]
    #[test]
    fn verify_shipped_binary_canonicalizes_relative_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stub_bin = write_stub_shipped_bin(dir.path(), "stub-foxhound-base", "deadbeef");
        let canonical_expected = std::fs::canonicalize(&stub_bin).expect("canonical stub");

        // Construct a genuine relative path from current_dir to stub_bin without mutating process cwd.
        let cwd = std::env::current_dir().expect("cwd");
        let mut relative_bin = PathBuf::new();
        for component in cwd.components() {
            if matches!(component, std::path::Component::Normal(_)) {
                relative_bin.push("..");
            }
        }
        for component in canonical_expected.components() {
            if let std::path::Component::Normal(part) = component {
                relative_bin.push(part);
            }
        }
        assert!(
            !relative_bin.is_absolute(),
            "test input must be a relative path: {}",
            relative_bin.display()
        );

        let verified = verify_shipped_binary(&relative_bin, CompileAxis::Base, "deadbeef", false)
            .expect("relative shipped binary verifies");
        assert!(
            verified.path.is_absolute(),
            "verified shipped binary path must be canonicalized to an absolute path, got {}",
            verified.path.display()
        );
        assert_eq!(verified.path, canonical_expected);
    }

    #[cfg(unix)]
    fn write_core_foxhound_collie_registry(registry: &Path) {
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        // Mirror core roster eligibility: foxhound supports raw + extraction (not browser);
        // collie supports browser + extraction (not raw).
        write_mock_competitor_with_scenarios(
            registry,
            "foxhound",
            &["cold"],
            std::slice::from_ref(&exe),
            "[scenarios.raw]\nsupported = true\nguarantees = []\n\n\
             [scenarios.browser]\nsupported = false\nnot_supported_reason = \"browser-only competitor scenario\"\nguarantees = []\n\n\
             [scenarios.extraction]\nsupported = true\nguarantees = []",
        );
        write_mock_competitor_with_scenarios(
            registry,
            "collie",
            &["cold"],
            &[exe],
            "[scenarios.raw]\nsupported = false\nnot_supported_reason = \"crawl-only scenario\"\nguarantees = []\n\n\
             [scenarios.browser]\nsupported = true\nguarantees = []\n\n\
             [scenarios.extraction]\nsupported = true\nguarantees = []",
        );
    }

    #[cfg(unix)]
    #[test]
    fn compare_fails_closed_when_shipped_bin_targets_both_foxhound_and_collie() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        // Non-existent path proves the multi-product guard fails fast BEFORE probing `--base-bin`/`--peak-bin`.
        let missing_bin = dir.path().join("does-not-exist");

        for (label, scenarios, base_bin, peak_bin) in [
            (
                "extraction with --base-bin",
                vec!["extraction".to_owned()],
                Some(missing_bin.clone()),
                None,
            ),
            (
                "extraction with --peak-bin",
                vec!["extraction".to_owned()],
                None,
                Some(missing_bin.clone()),
            ),
            (
                "raw+browser with --base-bin",
                vec!["raw".to_owned(), "browser".to_owned()],
                Some(missing_bin),
                None,
            ),
        ] {
            let mut req =
                test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 4739);
            req.tier = CampaignTier::Core;
            req.competitors = Vec::new();
            req.scenarios = scenarios;
            req.allow_dev_slot = true;
            req.allow_invalidated_artifact = false;
            req.registry_dir = Some(registry.clone());
            req.lock_path = Some(dir.path().join("compare-multi-product.lock"));
            req.base_bin = base_bin;
            req.peak_bin = peak_bin;

            let err = run_competitive_campaign_with_backend(&req, &backend)
                .expect_err(&format!("{label} must fail closed before probing"));
            assert!(
                matches!(err, MicroError::InvalidArgument(_)),
                "expected MicroError::InvalidArgument for {label}, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("foxhound") && msg.contains("collie"),
                "error for {label} must explain multi-product ambiguity: {msg}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn compare_allows_tier_core_single_product_scenario_with_shipped_bin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        // `--tier core --scenario raw --base-bin <foxhound>` selects both manifests in `selected`,
        // but ONLY `foxhound` is eligible on `raw`, so it must pass the guard and verify the binary.
        let stub_bin = write_stub_shipped_bin(dir.path(), "stub-foxhound-only", "deadbeef");
        let mut raw_only_req =
            test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 4739);
        raw_only_req.tier = CampaignTier::Core;
        raw_only_req.competitors = Vec::new();
        raw_only_req.scenarios = vec!["raw".to_owned()];
        raw_only_req.allow_dev_slot = true;
        raw_only_req.allow_invalidated_artifact = false;
        raw_only_req.quiet_cores = Vec::new();
        raw_only_req.registry_dir = Some(registry);
        raw_only_req.lock_path = Some(dir.path().join("compare-raw-only.lock"));
        raw_only_req.base_bin = Some(stub_bin);

        let err = run_competitive_campaign_with_backend(&raw_only_req, &backend).expect_err(
            "dev-isolated without quiet_cores fails at host session after passing binary guard",
        );
        assert!(
            matches!(err, MicroError::Host(_)),
            "--tier core --scenario raw --base-bin must clear multi-product guard and binary verification (expected Host error at open_host_session, got {err:?})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn compare_allows_tier_core_extraction_when_sibling_product_is_excluded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let stub_foxhound = write_stub_shipped_bin(dir.path(), "stub-foxhound-excl", "deadbeef");
        let stub_collie = write_stub_shipped_bin(dir.path(), "stub-collie-excl", "deadbeef");

        // Excluding `collie` lets Foxhound run `--tier core` across `raw`/`polite`/`extraction`
        // with its shipped binary without deadlocking against Collie's `extraction` support.
        let mut foxhound_req =
            test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 4739);
        foxhound_req.tier = CampaignTier::Core;
        foxhound_req.competitors = Vec::new();
        foxhound_req.exclude_competitors = vec!["collie".to_owned()];
        foxhound_req.scenarios = vec![
            "raw".to_owned(),
            "polite".to_owned(),
            "extraction".to_owned(),
        ];
        foxhound_req.allow_dev_slot = true;
        foxhound_req.allow_invalidated_artifact = false;
        foxhound_req.quiet_cores = Vec::new();
        foxhound_req.registry_dir = Some(registry.clone());
        foxhound_req.lock_path = Some(dir.path().join("compare-foxhound-excl.lock"));
        foxhound_req.base_bin = Some(stub_foxhound);

        let err = run_competitive_campaign_with_backend(&foxhound_req, &backend).expect_err(
            "dev-isolated without quiet_cores fails at host session after passing binary guard",
        );
        assert!(
            matches!(err, MicroError::Host(_)),
            "excluding collie must clear multi-product guard on extraction (expected Host error at open_host_session, got {err:?})"
        );

        // Excluding `foxhound` lets Collie run `--tier core` on `browser` with its shipped binary.
        let mut collie_req =
            test_compare_request(default_workspace_root(), "collie", "browser", 1, 4739);
        collie_req.tier = CampaignTier::Core;
        collie_req.competitors = Vec::new();
        collie_req.exclude_competitors = vec!["foxhound".to_owned()];
        collie_req.scenarios = vec!["browser".to_owned()];
        collie_req.allow_dev_slot = true;
        collie_req.allow_invalidated_artifact = false;
        collie_req.quiet_cores = Vec::new();
        collie_req.registry_dir = Some(registry);
        collie_req.lock_path = Some(dir.path().join("compare-collie-excl.lock"));
        collie_req.base_bin = Some(stub_collie);

        let err = run_competitive_campaign_with_backend(&collie_req, &backend).expect_err(
            "dev-isolated without quiet_cores fails at host session after passing binary guard",
        );
        assert!(
            matches!(err, MicroError::Host(_)),
            "excluding foxhound must clear multi-product guard on browser (expected Host error at open_host_session, got {err:?})"
        );
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case::empty("")]
    #[case::whitespace_only("   ")]
    #[case::misspelled("colie")]
    #[case::w8_arm("collie-stealth")]
    fn compare_rejects_invalid_exclude_competitors_entries(#[case] invalid_entry: &str) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 4739);
        req.tier = CampaignTier::Core;
        req.competitors = Vec::new();
        req.exclude_competitors = vec![invalid_entry.to_owned()];
        req.scenarios = vec!["raw".to_owned()];
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = false;
        req.quiet_cores = Vec::new();
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-invalid-excl.lock"));

        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("invalid exclude_competitors entry must fail closed");
        assert!(
            matches!(err, MicroError::InvalidArgument(_)),
            "invalid exclude_competitors `{invalid_entry}` must return MicroError::InvalidArgument, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn compare_trims_whitespace_in_exclude_competitors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let stub_foxhound = write_stub_shipped_bin(dir.path(), "stub-foxhound-trim", "deadbeef");
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 4739);
        req.tier = CampaignTier::Core;
        req.competitors = Vec::new();
        req.exclude_competitors = vec![" collie ".to_owned()];
        req.scenarios = vec!["extraction".to_owned()];
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = false;
        req.quiet_cores = Vec::new();
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-trim-excl.lock"));
        req.base_bin = Some(stub_foxhound);

        let err = run_competitive_campaign_with_backend(&req, &backend).expect_err(
            "dev-isolated without quiet_cores fails at host session after passing binary guard",
        );
        assert!(
            matches!(err, MicroError::Host(_)),
            "padded `\" collie \"` must trim and exclude collie before multi-product guard (expected Host error, got {err:?})"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end test exercises 999-page full log, 1001-page aggregated counters, duplicate substitution, and ineligible witness"
    )]
    fn build_trial_record_verifies_raw_visits_at_999_and_1001_rejects_dup_and_flags_ineligible() {
        use crate::types::{DeliveryTiming, WitnessEligibility};
        use crate::witness::raw_visit::{case_200_visit_digest_lanes, format_digest_lanes};

        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let host = test_host_identity();

        let make_items = |pages: u64, dup_42: bool| -> Vec<crate::adapter::AdapterItem> {
            (1..=pages)
                .map(|p| {
                    let effective = if dup_42 && p == 42 { 1 } else { p };
                    crate::adapter::AdapterItem {
                        url: format!("http://realistic.localhost:8080/sites/{pages}/{effective}"),
                        status: 200,
                        title: None,
                        main_text: None,
                        format: None,
                        fields: None,
                        script_marker: None,
                        rendered_page: None,
                        bytes: 0,
                    }
                })
                .collect()
        };

        let make_spec = |pages: u64, seed_url: &str| AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: seed_url.to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: pages,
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

        let make_exec =
            |pages: u64, items: Vec<crate::adapter::AdapterItem>| AdapterTrialExecution {
                lifecycle: LifecycleKind::Warm,
                termination: RunTermination::Exited { code: Some(0) },
                usage: crate::types::ProcessTreeUsage {
                    wall_seconds: 0.6,
                    ..crate::types::ProcessTreeUsage::default()
                },
                surviving_children: 0,
                output: Some(AdapterTrialOutput {
                    ok: true,
                    error: None,
                    pages_fetched: pages,
                    items,
                    browser_launched: false,
                    elapsed_ms: 600.0,
                    collie_actions: None,
                    delivery_timing: Some(DeliveryTiming::from_milestones(
                        Some(20.0),
                        Some(520.0),
                        600.0,
                        pages,
                    )),
                    handler_calls: None,
                    handled_mode: None,
                    rendered_lifetime: None,
                    container_pod: None,
                }),
                diagnostic: None,
            };

        // 1. 999 pages (full log): passes and retains delivery timing milestones separately.
        let cmp_req_999 = test_compare_request(ws.clone(), "foxhound", "raw", 999, 4776);
        let spec_999 = make_spec(999, "http://realistic.localhost:8080/sites/999/1");
        let mut observed_log_999 = Vec::new();
        let mut seq = 0_u64;
        for p in 1..=999_u64 {
            if p % 10 == 7 {
                observed_log_999.push(test_observed_request(
                    seq,
                    "realistic.localhost",
                    &format!("/sites/999/moved/{p}"),
                    301,
                ));
                seq += 1;
            }
            observed_log_999.push(test_observed_request(
                seq,
                "realistic.localhost",
                &format!("/sites/999/{p}"),
                200,
            ));
            seq += 1;
        }
        let obs_999 = serde_json::json!({ "requests": observed_log_999 });
        let ok_999 = build_trial_record(
            &cmp_req_999,
            "abc123",
            &host,
            &comp,
            "foxhound",
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-999-ok",
            &spec_999,
            &make_exec(999, make_items(999, false)),
            Some(&obs_999),
            None,
            &InvalidationState::Valid,
        );
        assert!(ok_999.same_work_ok, "{:?}", ok_999.failed_reason);
        assert!(ok_999.oracle_ok);
        assert_eq!(ok_999.verified_results, 999);
        assert_eq!(ok_999.witness_eligibility, WitnessEligibility::Eligible);
        let timing = ok_999.delivery_timing.expect("delivery timing retained");
        assert_eq!(timing.first_result_ms, Some(20.0));
        assert_eq!(timing.last_consumed_ms, Some(520.0));
        assert_eq!(timing.close_completed_ms, 600.0);
        assert!(
            timing
                .steady_rate_per_sec
                .is_some_and(|r| (r - 1996.0).abs() < 1e-6)
        );

        // 2. 1,001 pages (aggregated counters): passes clean, rejects duplicate substitution.
        let cmp_req_1001 = test_compare_request(ws, "foxhound", "raw", 1_001, 4776);
        let spec_1001 = make_spec(1_001, "http://realistic.localhost:8080/sites/1001/1");
        let build_agg = |dup_42: bool| -> serde_json::Value {
            let mut lanes = [0_u64; 4];
            for p in 1..=1_001_u64 {
                let effective = if dup_42 && p == 42 { 1 } else { p };
                let delta = case_200_visit_digest_lanes(
                    "realistic.localhost",
                    &format!("/sites/1001/{effective}"),
                );
                for (acc, d) in lanes.iter_mut().zip(delta) {
                    *acc = acc.wrapping_add(d);
                }
            }
            let digest = format_digest_lanes(lanes);
            let redirects = (1..=1_001_u64).filter(|p| p % 10 == 7).count() as u64;
            serde_json::json!({
                "mode": "benchmark_counters",
                "total_requests": 1_001 + redirects,
                "case_200_requests": 1_001,
                "case_error_requests": 0,
                "robots_requests": 0,
                "private_requests": 0,
                "case_200_visit_digest": digest,
                "hosts": {
                    "realistic.localhost": {
                        "requests": 1_001 + redirects,
                        "case_requests": 1_001 + redirects,
                        "case_200_requests": 1_001,
                        "case_error_requests": 0,
                        "robots_requests": 0,
                        "private_requests": 0,
                        "statuses": { "200": 1_001, "301": redirects },
                        "case_200_visit_digest": digest,
                    }
                }
            })
        };
        let obs_1001_ok = build_agg(false);
        let obs_1001_dup = build_agg(true);
        let ok_1001 = build_trial_record(
            &cmp_req_1001,
            "abc123",
            &host,
            &comp,
            "foxhound",
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-1001-ok",
            &spec_1001,
            &make_exec(1_001, make_items(1_001, false)),
            Some(&obs_1001_ok),
            None,
            &InvalidationState::Valid,
        );
        assert!(ok_1001.same_work_ok, "{:?}", ok_1001.failed_reason);
        assert_eq!(ok_1001.verified_results, 1_001);

        let rejected_1001 = build_trial_record(
            &cmp_req_1001,
            "abc123",
            &host,
            &comp,
            "foxhound",
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-1001-dup",
            &spec_1001,
            &make_exec(1_001, make_items(1_001, false)),
            Some(&obs_1001_dup),
            None,
            &InvalidationState::Valid,
        );
        assert!(!rejected_1001.same_work_ok);
        assert!(!rejected_1001.oracle_ok);
        assert!(rejected_1001.is_failed_or_disqualified());

        // 3. Unsupported witness -> reported as Ineligible and disqualified.
        let unsupported_spec = make_spec(10, "http://unsupported.example:8080/custom");
        let inelig = build_trial_record(
            &cmp_req_999,
            "abc123",
            &host,
            &comp,
            "foxhound",
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-inelig",
            &unsupported_spec,
            &make_exec(10, Vec::new()),
            Some(&obs_999),
            None,
            &InvalidationState::Valid,
        );
        assert!(!inelig.witness_eligibility.is_eligible());
        assert!(!inelig.same_work_ok);
        assert!(inelig.is_failed_or_disqualified());
    }

    fn handled_test_items(
        answers: &goodfetch_test_support::ArticleAnswers,
        tamper_second: bool,
    ) -> Vec<crate::adapter::AdapterItem> {
        answers
            .pages
            .iter()
            .enumerate()
            .map(|(idx, ans)| {
                let mut fields: BTreeMap<String, serde_json::Value> =
                    crate::witness::handled::expected_fields_for_article(answers, ans)
                        .into_iter()
                        .map(|(k, _, v)| {
                            (
                                k.to_owned(),
                                v.map_or(serde_json::Value::Null, serde_json::Value::String),
                            )
                        })
                        .collect();
                if tamper_second && idx == 1 {
                    fields.insert("id".to_owned(), serde_json::json!("S-TAMPERED"));
                }
                crate::adapter::AdapterItem {
                    url: format!("http://article.localhost:8080{}", ans.path),
                    status: 200,
                    title: Some(ans.title.clone()),
                    main_text: None,
                    format: Some("fields".to_owned()),
                    fields: Some(fields),
                    script_marker: None,
                    rendered_page: None,
                    bytes: 512,
                }
            })
            .collect()
    }

    fn handled_test_exec(
        items: Vec<crate::adapter::AdapterItem>,
        calls: Option<u64>,
    ) -> AdapterTrialExecution {
        let mut exec = make_extraction_exec(items);
        if let Some(out) = exec.output.as_mut() {
            out.handler_calls = calls;
            out.handled_mode = Some("read".to_owned());
        }
        exec
    }

    #[test]
    fn build_trial_record_handled_witness_rejects_altered_fields_count_only_and_omitted_callbacks()
    {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let req = test_compare_request(ws, "foxhound", "handled", 2, 4777);
        let host = test_host_identity();
        let (answers, obs) = sample_extraction_answers_and_obs();
        let spec = article_test_spec("handled", false);
        let eval = |id, items, calls| {
            build_trial_record(
                &req,
                "abc123",
                &host,
                &comp,
                "foxhound",
                "handled",
                CompileAxis::Base,
                GuaranteeAxis::Matched,
                0,
                id,
                &spec,
                &handled_test_exec(items, calls),
                Some(&obs),
                Some(&answers),
                &InvalidationState::Valid,
            )
        };

        let clean = eval(
            "att-handled-ok",
            handled_test_items(&answers, false),
            Some(2),
        );
        assert!(clean.same_work_ok, "{:?}", clean.failed_reason);
        assert!(clean.oracle_ok);
        assert_eq!(clean.verified_results, 2);

        let altered = eval(
            "att-handled-altered",
            handled_test_items(&answers, true),
            Some(2),
        );
        assert!(!altered.same_work_ok);
        assert!(!altered.oracle_ok);
        assert_eq!(altered.verified_results, 1);
        assert!(
            altered
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("/sites/2/2") && r.contains("id")),
            "altered field at correct count must fail naming field: {:?}",
            altered.failed_reason
        );

        let count_only_items: Vec<crate::adapter::AdapterItem> = answers
            .pages
            .iter()
            .map(|ans| crate::adapter::AdapterItem {
                url: format!("http://article.localhost:8080{}", ans.path),
                status: 200,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 64,
            })
            .collect();
        let count_only = eval("att-handled-count-only", count_only_items, None);
        assert!(!count_only.same_work_ok);
        assert_eq!(count_only.verified_results, 0);
        assert!(
            count_only
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("count-only")),
            "count-only adapter must be rejected: {:?}",
            count_only.failed_reason
        );
    }

    #[test]
    fn unsupported_rivals_are_recorded_with_reason_and_zero_ratio() {
        let ws = default_workspace_root();
        let registry = default_registry_dir(&ws);
        let foxhound = load_competitor_dir(&registry.join("foxhound"), &ws).expect("load foxhound");
        let crawlee_js =
            load_competitor_dir(&registry.join("crawlee-js"), &ws).expect("load crawlee-js");
        let axes = vec![(CompileAxis::Peak, GuaranteeAxis::Matched)];
        let scenarios = vec!["rendered".to_owned()];

        let unsupported = collect_unsupported_rivals(&[foxhound, crawlee_js], &axes, &scenarios);
        assert_eq!(unsupported.len(), 1);
        assert_eq!(unsupported[0].rival, "crawlee-js");
        assert_eq!(unsupported[0].family, "rendered");
        assert!(
            unsupported[0].reason.contains("Playwright"),
            "expected manifest not_supported_reason, got {:?}",
            unsupported[0].reason
        );
    }

    fn rendered_warm_test_exec(
        pages: u64,
        engine_pid: u32,
        engine_label: &str,
    ) -> AdapterTrialExecution {
        let items: Vec<crate::adapter::AdapterItem> = (1..=pages)
            .map(|n| crate::adapter::AdapterItem {
                url: format!("http://rendered.localhost:8080/sites/{pages}/{n}"),
                status: 200,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: Some(crate::witness::rendered::expected_rendered_script_marker(
                    pages, n,
                )),
                rendered_page: Some(crate::types::RenderedPageEvidence {
                    account: Some(crate::witness::rendered::DEFAULT_RENDERED_ACCOUNT.to_owned()),
                    viewport: Some(crate::witness::rendered::DEFAULT_RENDERED_VIEWPORT),
                    sandbox: Some(crate::types::SandboxCondition::Full),
                    session_id: None,
                    browser_context_id: None,
                    browser_pid: None,
                }),
                bytes: 512,
            })
            .collect();
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.4,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: pages,
                items,
                browser_launched: true,
                elapsed_ms: 400.0,
                collie_actions: None,
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: Some(crate::types::RenderedLifetimeEvidence {
                    driver_process: crate::types::ProcessStartIdentity {
                        pid: 9001,
                        start_time_ticks: Some(500),
                        boot_id: Some("boot-a".to_owned()),
                    },
                    engine_process: Some(crate::types::ProcessStartIdentity {
                        pid: engine_pid,
                        start_time_ticks: Some(u64::from(engine_pid)),
                        boot_id: Some("boot-a".to_owned()),
                    }),
                    engine_instance_id: engine_label.to_owned(),
                    browser_processes: Vec::new(),
                    browser_instance_ids: Vec::new(),
                    browser_lifetime: crate::types::BrowserLifetimeScope::FreshPerJob,
                    session_reuse: crate::types::SessionReuseScope::FreshPerJob,
                    requested_page_cache: PageCacheMode::Unchanged,
                    applied_page_cache: PageCacheMode::Unchanged,
                    requested_browser_cache_verify: crate::types::BrowserCacheVerifyMode::Changed,
                    applied_browser_cache_verify: crate::types::BrowserCacheVerifyMode::Changed,
                    opening_metrics: crate::types::BrowserOpeningMetrics::default(),
                    identity_settings: None,
                    lending_isolation: crate::types::LendingIsolationEvidence::all_preserved(),
                    sandbox: crate::types::SandboxCondition::Full,
                    chrome_version: None,
                }),
                container_pod: None,
            }),
            diagnostic: None,
        }
    }

    #[test]
    fn mislabeled_warm_engine_spawn_invalidates_cell_records() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("load foxhound");
        let mut req = test_compare_request(ws, "foxhound", "rendered", 5, 42);
        req.lifecycle = LifecycleKind::Warm;
        let host = test_host_identity();
        let spec = AdapterTrialSpec {
            scenario: "rendered".to_owned(),
            seed_url: "http://rendered.localhost:8080/sites/5/1".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 5,
            concurrency: 16,
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "peak-matched".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra: BTreeMap::new(),
        };
        let obs = serde_json::json!({
            "requests": (1..=5).map(|n| crate::witness::raw_visit::tests::test_obs_req(
                n,
                "rendered.localhost",
                &format!("/sites/5/{n}"),
                200,
            )).collect::<Vec<_>>(),
            "unrecorded_requests": 0,
        });
        let exec_a = rendered_warm_test_exec(5, 9101, "eng-1");
        let exec_b = rendered_warm_test_exec(5, 9102, "eng-2");
        let mut records = vec![
            build_trial_record(
                &req,
                "abc",
                &host,
                &comp,
                "foxhound",
                "rendered",
                CompileAxis::Peak,
                GuaranteeAxis::Matched,
                0,
                "warm-b0",
                &spec,
                &exec_a,
                Some(&obs),
                None,
                &InvalidationState::Valid,
            ),
            build_trial_record(
                &req,
                "abc",
                &host,
                &comp,
                "foxhound",
                "rendered",
                CompileAxis::Peak,
                GuaranteeAxis::Matched,
                1,
                "warm-b1",
                &spec,
                &exec_b,
                Some(&obs),
                None,
                &InvalidationState::Valid,
            ),
        ];
        assert!(records[0].same_work_ok && records[1].same_work_ok);
        assert!(invalidate_mislabeled_lifecycle_records(&mut records));
        assert!(!records[0].invalidation.is_valid() && !records[1].invalidation.is_valid());
        assert!(!records[0].same_work_ok && !records[1].same_work_ok);
        assert_eq!(records[0].verified_results, 0);
        assert!(
            records[1]
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("spawned a new engine per job"))
        );

        // Rendered records lacking `rendered_lifetime` must also fail closed.
        let mut missing_lt = records[0].clone();
        missing_lt.invalidation = InvalidationState::Valid;
        missing_lt.same_work_ok = true;
        missing_lt.oracle_ok = true;
        missing_lt.verified_results = 5;
        missing_lt.failed_reason = None;
        missing_lt.rendered_lifetime = None;
        let mut missing_slice = vec![missing_lt];
        assert!(invalidate_mislabeled_lifecycle_records(&mut missing_slice));
        assert!(!missing_slice[0].invalidation.is_valid());
        assert!(!missing_slice[0].same_work_ok);
        assert!(
            missing_slice[0]
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("rendered_lifetime"))
        );
    }

    fn test_host_with_shipped_binaries(base_sha: &str, peak_sha: &str) -> HostIdentity {
        let make =
            |axis: CompileAxis, path: &str, sha256: &str, allocator: &str| VerifiedShippedBinary {
                axis,
                path: PathBuf::from(path),
                sha256: sha256.to_owned(),
                build_info: ShippedBinaryBuildInfo {
                    target_triple: crate::types::SHIPPED_LINUX_MUSL_TARGET.to_owned(),
                    profile: if axis == CompileAxis::Base {
                        "release".to_owned()
                    } else {
                        "release-peak".to_owned()
                    },
                    allocator: allocator.to_owned(),
                    pgo_corpus_sha256: (axis == CompileAxis::Peak)
                        .then(|| "sha256:heldout-pgo".to_owned()),
                    symbol_ordering: axis == CompileAxis::Peak,
                    commit_sha: "707f6eabbf".to_owned(),
                    tree_dirty: false,
                },
            };
        let mut host = test_host_identity();
        ShippedBinariesMetadata {
            base: Some(make(
                CompileAxis::Base,
                "/opt/goodfetch/goodfetch-base",
                base_sha,
                "system",
            )),
            peak: Some(make(
                CompileAxis::Peak,
                "/opt/goodfetch/goodfetch-peak",
                peak_sha,
                "mimalloc",
            )),
        }
        .record_into_host(&mut host)
        .expect("record shipped binaries");
        host
    }

    fn test_minimal_ok_spec_and_exec() -> (AdapterTrialSpec, AdapterTrialExecution) {
        let spec = AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: "http://127.0.0.1:8080/page/0".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 1,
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
        let exec = AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.1,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: 1,
                items: Vec::new(),
                browser_launched: false,
                elapsed_ms: 100.0,
                collie_actions: None,
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: None,
        };
        (spec, exec)
    }

    #[test]
    fn r1_first_party_arms_sharing_shipped_axis_binary_pass_provenance_and_cross_axis_fails() {
        let ws = default_workspace_root();
        let reg = default_registry_dir(&ws);
        let fox_comp = load_competitor_dir(&reg.join("foxhound"), &ws).expect("load foxhound");
        let collie_comp = load_competitor_dir(&reg.join("collie"), &ws).expect("load collie");
        let req = test_compare_request(ws, "raw", "foxhound", 1, 4749);
        let host =
            test_host_with_shipped_binaries("sha256:base-shipped-bin", "sha256:peak-shipped-bin");
        let (spec, exec) = test_minimal_ok_spec_and_exec();

        let mut records = Vec::new();
        for axis in [CompileAxis::Base, CompileAxis::Peak] {
            for (comp, arm, scenario) in [
                (&fox_comp, "foxhound", "raw"),
                (&collie_comp, "collie", "browser"),
                (&collie_comp, "collie-guard-off", "collie"),
            ] {
                let mut rec = build_trial_record(
                    &req,
                    "707f6eabbf",
                    &host,
                    comp,
                    arm,
                    scenario,
                    axis,
                    GuaranteeAxis::Matched,
                    0,
                    &format!("{arm}-{}-b0", axis.label()),
                    &spec,
                    &exec,
                    None,
                    None,
                    &InvalidationState::Valid,
                );
                assert!(
                    rec.provenance
                        .as_ref()
                        .expect("prov")
                        .declared_shared_binary,
                    "first-party shipped binary on `{arm}:{}` must declare shared binary usage",
                    axis.label()
                );
                rec.provenance
                    .as_mut()
                    .expect("prov")
                    .declared_guarantees
                    .clear();
                records.push(rec);
            }
        }
        let audit = crate::views::audit_trials_provenance(
            &records,
            crate::types::ExecutionClass::StrictExclusive,
        );
        assert!(
            audit.claim_eligible && audit.violations.is_empty(),
            "first-party arms sharing the shipped binary on the same compile axis must pass provenance audit: {:?}",
            audit.violations
        );

        // Reusing the SAME shipped binary digest across Base and Peak must still fail closed.
        let bad_host = test_host_with_shipped_binaries(
            "sha256:duplicate-across-axes",
            "sha256:duplicate-across-axes",
        );
        let cross_records: Vec<_> = [CompileAxis::Base, CompileAxis::Peak]
            .into_iter()
            .map(|axis| {
                build_trial_record(
                    &req,
                    "707f6eabbf",
                    &bad_host,
                    &fox_comp,
                    "foxhound",
                    "raw",
                    axis,
                    GuaranteeAxis::Matched,
                    0,
                    &format!("fox-{}-b0", axis.label()),
                    &spec,
                    &exec,
                    None,
                    None,
                    &InvalidationState::Valid,
                )
            })
            .collect();
        let cross_axis_audit = crate::views::audit_trials_provenance(
            &cross_records,
            crate::types::ExecutionClass::StrictExclusive,
        );
        assert!(
            !cross_axis_audit.claim_eligible
                && cross_axis_audit.violations.iter().any(|v| {
                    v.kind == crate::types::ProvenanceViolationKind::UndeclaredBinaryReuse
                }),
            "reusing identical shipped binary across Base and Peak must fail closed even with declared_shared_binary: {:?}",
            cross_axis_audit.violations
        );
    }

    struct SplitProbeBackend {
        inner: MockCompareBackend,
        block_start_probe: crate::types::HostProbe,
        mid_block_probe: crate::types::HostProbe,
        host_wide_calls: std::sync::atomic::AtomicUsize,
        reserved_calls: std::sync::atomic::AtomicUsize,
        mid_block_calls: std::sync::atomic::AtomicUsize,
    }

    impl SplitProbeBackend {
        fn new(
            block_start_probe: crate::types::HostProbe,
            mid_block_probe: crate::types::HostProbe,
        ) -> Self {
            Self {
                inner: MockCompareBackend::new(Vec::new()),
                block_start_probe,
                mid_block_probe,
                host_wide_calls: std::sync::atomic::AtomicUsize::new(0),
                reserved_calls: std::sync::atomic::AtomicUsize::new(0),
                mid_block_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl HostBackend for SplitProbeBackend {
        fn capabilities(&self) -> crate::types::HostCapabilities {
            self.inner.capabilities()
        }

        fn probe(&self) -> Result<crate::types::HostProbe, crate::types::HostError> {
            self.host_wide_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.block_start_probe.clone())
        }

        fn probe_reserved_cores(
            &self,
            _reserved_cores: &[u32],
        ) -> Result<crate::types::HostProbe, crate::types::HostError> {
            self.reserved_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.block_start_probe.clone())
        }

        fn probe_mid_block(
            &self,
            _reserved_cores: &[u32],
        ) -> Result<crate::types::HostProbe, crate::types::HostError> {
            self.mid_block_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.mid_block_probe.clone())
        }

        fn build_identity(
            &self,
            ctx: &IdentityContext,
        ) -> Result<HostIdentity, crate::types::HostError> {
            self.inner.build_identity(ctx)
        }

        fn prepare_page_cache(
            &self,
            executable: &Path,
            mode: PageCacheMode,
        ) -> Result<(), crate::types::HostError> {
            self.inner.prepare_page_cache(executable, mode)
        }

        fn run_workload(
            &self,
            spec: &crate::types::CommandSpec,
        ) -> Result<crate::types::WorkloadRun, crate::types::HostError> {
            self.inner.run_workload(spec)
        }

        fn resolve_canonical_chrome(&self) -> Result<CanonicalChrome, String> {
            self.inner.resolve_canonical_chrome()
        }
    }

    #[test]
    fn compare_uses_host_wide_probe_at_block_start_and_scoped_probe_mid_block() {
        use crate::witness::rendered::DefaultsSettlementVerdict;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-a", &["cold"], std::slice::from_ref(&exe));
        write_mock_competitor(&registry, "mock-b", &["cold"], &[exe]);

        let make_req = |allow_invalidated: bool, lock_name: &str| {
            let mut req = test_compare_request(default_workspace_root(), "mock-a", "raw", 1, 4743);
            req.competitors = vec!["mock-a".to_owned(), "mock-b".to_owned()];
            req.allow_dev_slot = false;
            req.allow_invalidated_artifact = allow_invalidated;
            req.lifecycle = LifecycleKind::Cold;
            req.registry_dir = Some(registry.clone());
            req.lock_path = Some(dir.path().join(lock_name));
            req
        };

        // 1. Quiet block-start (`probe`) + quiet scoped mid/post-block (`probe_mid_block`).
        let quiet = MockCompareBackend::quiet_probe();
        let mut scoped_quiet = quiet.clone();
        scoped_quiet.cpu_psi_some_avg10 = Some(0.0);
        scoped_quiet.io_psi_some_avg10 = Some(0.0);
        let ok_backend = SplitProbeBackend::new(quiet.clone(), scoped_quiet.clone());
        let ok_report =
            run_competitive_campaign_with_backend(&make_req(false, "ok.lock"), &ok_backend)
                .expect("campaign with quiet block-start and quiet scoped mid-block must succeed");
        assert!(ok_backend.host_wide_calls.load(Ordering::SeqCst) >= 4);
        assert_eq!(ok_backend.mid_block_calls.load(Ordering::SeqCst), 6);
        assert!(ok_report.publishable);
        assert_eq!(
            ok_report.defaults_settlement,
            Some(DefaultsSettlementVerdict::EligibleToSettle)
        );

        // 2. External CPU & I/O PSI breach returned by `probe_mid_block` fails closed
        //    AND propagates into `evaluate_defaults_settlement` when allowed to emit.
        let mut ext_breach = quiet.clone();
        ext_breach.cpu_psi_some_avg10 = Some(3.5);
        ext_breach.io_psi_some_avg10 = Some(3.2);
        let fail_backend = SplitProbeBackend::new(quiet.clone(), ext_breach.clone());
        let err =
            run_competitive_campaign_with_backend(&make_req(false, "fail.lock"), &fail_backend)
                .expect_err("mid-block external CPU/IO PSI breach must fail closed");
        assert!(fail_backend.host_wide_calls.load(Ordering::SeqCst) >= 2);
        assert_eq!(fail_backend.mid_block_calls.load(Ordering::SeqCst), 1);
        assert!(err.to_string().contains("CPU PSI some avg10"));
        assert!(err.to_string().contains("disk I/O PSI some avg10"));

        let inv_backend = SplitProbeBackend::new(quiet, ext_breach);
        let inv_report =
            run_competitive_campaign_with_backend(&make_req(true, "inv.lock"), &inv_backend)
                .expect("allow_invalidated_artifact returns invalidated report");
        assert!(!inv_report.publishable);
        match inv_report.defaults_settlement {
            Some(DefaultsSettlementVerdict::CannotSettle { reasons }) => {
                let joined = reasons.join("; ");
                assert!(joined.contains("cpu_psi_some_avg10"), "got: {joined}");
                assert!(joined.contains("io_psi_some_avg10"), "got: {joined}");
            }
            other => panic!("expected CannotSettle from mid-block external PSI, got {other:?}"),
        }

        // 3. Block-start stays strictly non-scoped (`probe_for_class`), never `probe_mid_block`.
        let mut noisy_start = MockCompareBackend::quiet_probe();
        noisy_start.reserved_cores_idle_percent = Some(40.0);
        let noisy_start_backend = SplitProbeBackend::new(noisy_start, scoped_quiet);
        let mut dev_req = make_req(false, "start.lock");
        dev_req.allow_dev_slot = true;
        dev_req.quiet_cores = vec![0, 1];
        let start_err = run_competitive_campaign_with_backend(&dev_req, &noisy_start_backend)
            .expect_err("noisy host at block-start must refuse via probe_for_class");
        assert!(noisy_start_backend.reserved_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            noisy_start_backend.mid_block_calls.load(Ordering::SeqCst),
            0
        );
        assert!(matches!(
            start_err,
            MicroError::Host(crate::types::HostError::QuietWindowExpired { .. })
        ));
    }

    fn eval_w8_verdict(
        arm: &str,
        spec: &AdapterTrialSpec,
        adapter_ok: bool,
        pages: u64,
        verdict: &crate::witness::antibot_w8::W8TrialVerdict,
    ) -> (u64, u64, bool, bool, Option<String>) {
        evaluate_trial_verification(
            arm,
            crate::antibot_w8::W8_SCENARIO_NAME,
            spec,
            adapter_ok,
            pages,
            pages,
            None,
            None,
            None,
            None,
            None,
            Some(verdict),
        )
    }

    #[test]
    fn evaluate_trial_verification_zeros_w8_verified_results_on_failure_and_preserves_reason() {
        use crate::antibot_w8::{
            AntibotW8TrialEvidence, W8_SCENARIO_NAME, default_dimensions_for_arm,
        };
        use crate::types::WitnessEligibility;
        use crate::witness::antibot_w8::W8TrialVerdict;

        let spec = AdapterTrialSpec {
            scenario: W8_SCENARIO_NAME.to_owned(),
            seed_url: "http://2.access.test:18080/probe".to_owned(),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: 3,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Default,
            profile_name: "base-default".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 30_000,
            extra: BTreeMap::new(),
        };
        let dims = default_dimensions_for_arm("collie", GuaranteeAxis::Default, Some(159));
        let empty_ev = AntibotW8TrialEvidence::from_task_outcomes(dims, Vec::new());

        // 1. `!adapter_ok` must zero verified_results and preserve failure_reason.
        let crashed_verdict = W8TrialVerdict {
            ok: false,
            same_work_ok: true,
            verified_tasks: 3,
            false_success_count: 0,
            eligibility: WitnessEligibility::Eligible,
            evidence: empty_ev.clone(),
            failure_reason: Some("arm `collie` reported ok=false".to_owned()),
            same_work_failure_reason: None,
        };
        let (verified, false_succ, same_work, oracle_ok, err) =
            eval_w8_verdict("collie", &spec, false, 3, &crashed_verdict);
        assert_eq!(
            (verified, false_succ, same_work, oracle_ok),
            (0, 0, false, false)
        );
        assert_eq!(err.as_deref(), Some("arm `collie` reported ok=false"));

        // 2. `!same_work_ok` with `adapter_ok == true` must zero verified_results.
        let partial_verdict = W8TrialVerdict {
            ok: false,
            same_work_ok: false,
            verified_tasks: 2,
            false_success_count: 1,
            eligibility: WitnessEligibility::Eligible,
            evidence: empty_ev.clone(),
            failure_reason: Some("missing task".to_owned()),
            same_work_failure_reason: Some("probe_not_run".to_owned()),
        };
        let (verified, false_succ, same_work, oracle_ok, err) =
            eval_w8_verdict("collie", &spec, true, 2, &partial_verdict);
        assert_eq!(
            (verified, false_succ, same_work, oracle_ok),
            (0, 1, false, false)
        );
        assert_eq!(err.as_deref(), Some("missing task"));

        // 3. ADR 0150 Ineligible with `!adapter_ok` must still preserve failure_reason.
        let ineligible_verdict = W8TrialVerdict {
            ok: false,
            same_work_ok: false,
            verified_tasks: 1,
            false_success_count: 0,
            eligibility: WitnessEligibility::Ineligible {
                reason: "ADR 0150 wording violation".to_owned(),
            },
            evidence: empty_ev,
            failure_reason: Some("ADR 0150 wording violation on arm `rogue`".to_owned()),
            same_work_failure_reason: None,
        };
        let (verified, false_succ, same_work, oracle_ok, err) =
            eval_w8_verdict("rogue", &spec, false, 1, &ineligible_verdict);
        assert_eq!(
            (verified, false_succ, same_work, oracle_ok),
            (0, 0, false, false)
        );
        assert!(
            err.as_deref()
                .is_some_and(|r| r.contains("ADR 0150 wording violation"))
        );
    }

    fn sample_firecrawl_local_raw_fixture()
    -> (AdapterTrialSpec, serde_json::Value, AdapterTrialExecution) {
        let spec = AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: "http://realistic.localhost:8080/sites/1/1".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 1,
            concurrency: 1,
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "peak-matched".to_owned(),
            respect_robots: false,
            render_js: false,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra: BTreeMap::new(),
        };
        let obs = serde_json::json!({
            "requests": [{"path": "/sites/1/1", "status": 200}],
            "robots_requests": 0
        });
        let exec = AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.5,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: 1,
                items: vec![crate::adapter::AdapterItem {
                    url: spec.seed_url.clone(),
                    status: 200,
                    title: Some("ok".to_owned()),
                    main_text: None,
                    format: None,
                    fields: None,
                    script_marker: None,
                    rendered_page: None,
                    bytes: 128,
                }],
                browser_launched: false,
                elapsed_ms: 500.0,
                collie_actions: None,
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: None,
        };
        (spec, obs, exec)
    }

    fn sample_invalid_pod_evidence(
        manifest: &crate::competitor::ContainerScaffoldManifest,
    ) -> crate::container_pod::ContainerPodEvidence {
        crate::container_pod::ContainerPodEvidence {
            deployment_shape: manifest.deployment_shape.clone(),
            pod_name: "gf-bad-pod".to_owned(),
            executable: manifest.executable.clone(),
            image_digest: manifest.image_digest.clone(),
            effective_options: BTreeMap::new(),
            unavailable_hosted_features: Vec::new(),
            accounted_containers: vec!["firecrawl-local".to_owned()],
            omitted_children: vec!["rogue-sidecar".to_owned()],
            missing_required_services: Vec::new(),
            per_container: BTreeMap::new(),
            total_peak_sum_pss_bytes: 1024,
            total_ram_gb_seconds: 0.01,
            total_cpu_user_seconds: 0.05,
            total_cpu_system_seconds: 0.01,
            total_cpu_total_seconds: 0.06,
            total_processes_observed: 1,
            memory_samples: 1,
            surviving_containers: 2,
        }
    }

    #[test]
    fn compare_container_trial_rejects_missing_or_invalid_pod_evidence() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("firecrawl-local"), &ws)
            .expect("load firecrawl-local");
        let req = test_compare_request(ws, "firecrawl-local", "raw", 1, 42);
        let host = test_host_identity();
        let (spec, obs, exec_missing_pod) = sample_firecrawl_local_raw_fixture();
        let build_rec = |attempt: &str, exec: &AdapterTrialExecution| {
            build_trial_record_with_allocator(
                &req,
                "0000000",
                &host,
                &comp,
                "firecrawl-local",
                "raw",
                CompileAxis::Peak,
                GuaranteeAxis::Matched,
                0,
                attempt,
                &spec,
                exec,
                Some(&obs),
                None,
                None,
                &InvalidationState::Valid,
                Some("mimalloc"),
            )
        };

        let rec = build_rec("firecrawl-local-b0", &exec_missing_pod);
        assert!(
            !rec.same_work_ok,
            "container competitor missing container_pod evidence must fail same_work_ok in compare"
        );
        assert!(
            !rec.oracle_ok,
            "container competitor missing container_pod evidence must fail oracle_ok in compare"
        );
        assert_eq!(rec.verified_results, 0);
        assert!(
            rec.failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("container_pod")),
            "expected container_pod failure reason, got {:?}",
            rec.failed_reason
        );

        // Inject run label only for container competitors.
        let mut profile = comp
            .manifest
            .profiles
            .get(CompileAxis::Peak, GuaranteeAxis::Matched)
            .expect("firecrawl-local profile")
            .clone();
        let injected = inject_compare_container_run_label(&comp, &mut profile, 8080, "b0");
        assert!(injected.is_some());
        assert_eq!(profile.env.get(BENCH_POD_RUN_ENV), injected.as_ref());

        // Container pod with omitted child and surviving containers must fail closed.
        let manifest = comp
            .manifest
            .container
            .as_ref()
            .expect("container manifest");
        let mut bad_exec = exec_missing_pod;
        bad_exec.output.as_mut().expect("output").container_pod =
            Some(sample_invalid_pod_evidence(manifest));
        let mut bad_rec = build_rec("firecrawl-local-b1", &bad_exec);
        assert!(!bad_rec.same_work_ok);
        assert!(!bad_rec.oracle_ok);
        assert_eq!(bad_rec.verified_results, 0);
        assert_eq!(bad_rec.surviving_children, 2);
        assert!(
            bad_rec
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("rogue-sidecar")),
            "expected omitted child diagnostic, got {:?}",
            bad_rec.failed_reason
        );

        // Surviving container propagation from post-teardown label scan.
        propagate_surviving_containers_to_records(
            std::slice::from_mut(&mut bad_rec),
            "firecrawl-local",
            LifecycleKind::Cold,
            1,
            "container scaffold left 1 surviving container(s)",
        );
        assert_eq!(bad_rec.surviving_children, 3);
    }

    #[cfg(unix)]
    fn run_compare_container_guard_child() {
        use crate::container_pod::ContainerRunLabelGuard;

        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("firecrawl-local"), &ws)
            .expect("load firecrawl-local");
        let req = test_compare_request(ws, "firecrawl-local", "raw", 1, 42);
        let host = test_host_identity();
        let (spec, obs, exec_missing_pod) = sample_firecrawl_local_raw_fixture();
        let mut guarded_rec = build_trial_record_with_allocator(
            &req,
            "0000000",
            &host,
            &comp,
            "firecrawl-local",
            "raw",
            CompileAxis::Peak,
            GuaranteeAxis::Matched,
            0,
            "firecrawl-local-b0",
            &spec,
            &exec_missing_pod,
            Some(&obs),
            None,
            None,
            &InvalidationState::Valid,
            Some("mimalloc"),
        );
        guarded_rec.same_work_ok = true;
        guarded_rec.oracle_ok = true;
        guarded_rec.verified_results = 5;
        guarded_rec.surviving_children = 0;
        guarded_rec.failed_reason = None;

        let guard = ContainerRunLabelGuard::new("compare-firecrawl-local-99-8080-b0");
        verify_and_propagate_surviving_containers(
            std::slice::from_mut(&mut guarded_rec),
            "firecrawl-local",
            LifecycleKind::Cold,
            guard,
        );
        assert!(!guarded_rec.same_work_ok);
        assert!(!guarded_rec.oracle_ok);
        assert_eq!(guarded_rec.verified_results, 0);
        assert_eq!(guarded_rec.surviving_children, 1);
        assert!(
            guarded_rec
                .failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("compare-firecrawl-local-99-8080-b0")),
            "expected run label in failed_reason, got {:?}",
            guarded_rec.failed_reason
        );
    }

    #[cfg(unix)]
    #[test]
    fn compare_container_guard_cleans_up_leaked_containers_and_fails_records() {
        use crate::container_pod::tests::run_test_with_fake_podman_on_path;

        const CHILD_ENV: &str = "GF_TEST_COMPARE_CONTAINER_GUARD_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            run_compare_container_guard_child();
            return;
        }

        let calls = run_test_with_fake_podman_on_path(
            "compare::tests::compare_container_guard_cleans_up_leaked_containers_and_fails_records",
            (CHILD_ENV, "1"),
            &["cid-cmp-1"],
            "pod-cmp-1",
        );
        assert!(
            calls
                .iter()
                .any(|line| line == "rm -f --volumes -t 0 cid-cmp-1"),
            "compare must force-remove leaked containers with --volumes; calls={calls:?}"
        );
        assert!(
            calls.iter().any(|line| line == "pod rm -f -t 0 pod-cmp-1"),
            "compare must force-remove leaked pods; calls={calls:?}"
        );
    }

    #[test]
    fn w8_first_party_arms_and_stock_headful_chrome_resolve_and_cohort_declares_w8() {
        let ws = default_workspace_root();
        let all = discover_competitors(&default_registry_dir(&ws), &ws).expect("discover");

        // Explicit W8 first-party arms + stock-headful-chrome must resolve against real registry.
        let matched = filter_competitors(
            all.clone(),
            CampaignTier::Full,
            &[
                "collie-stealth-engine".to_owned(),
                "foxhound-identified".to_owned(),
                "stock-headful-chrome".to_owned(),
            ],
            &[],
        )
        .expect("empty exclude_competitors must succeed");
        let names: BTreeSet<&str> = matched.iter().map(|c| c.manifest.name.as_str()).collect();
        assert_eq!(
            names,
            BTreeSet::from(["collie", "foxhound", "playwright"]),
            "W8 arm aliases must map to their underlying manifests"
        );

        // lightpanda and firecrawl must explicitly declare [scenarios.w8-antibot].
        for slug in ["lightpanda", "firecrawl"] {
            let comp = all
                .iter()
                .find(|c| c.manifest.name == slug)
                .unwrap_or_else(|| panic!("missing competitor `{slug}`"));
            assert!(
                comp.manifest
                    .scenarios
                    .contains_key(crate::antibot_w8::W8_SCENARIO_NAME),
                "`{slug}` must declare `[scenarios.w8-antibot]` in competitor.toml"
            );
        }
    }

    #[test]
    fn timed_out_cold_trial_with_ok_json_never_passes_oracle_or_same_work() {
        let ws = default_workspace_root();
        let all = discover_competitors(&default_registry_dir(&ws), &ws).expect("discover");
        let comp = all
            .into_iter()
            .find(|c| c.manifest.name == "collie")
            .expect("collie manifest");
        let plan = crate::antibot_w8::rung1_core_browser_tasks();
        let mut extra = BTreeMap::new();
        extra.insert(
            crate::witness::antibot_w8::W8_PLAN_SPEC_KEY.to_owned(),
            serde_json::to_value(&plan).expect("serialize plan"),
        );
        let spec = AdapterTrialSpec {
            scenario: crate::antibot_w8::W8_SCENARIO_NAME.to_owned(),
            seed_url: "http://2.access.test:18080/probe".to_owned(),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: 3,
            concurrency: 1,
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Default,
            profile_name: "peak-default".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 1000,
            extra,
        };
        let items: Vec<crate::adapter::AdapterItem> = plan
            .iter()
            .map(|t| {
                let mut fields = BTreeMap::new();
                fields.insert("task_id".to_owned(), serde_json::json!(t.task_id));
                crate::adapter::AdapterItem {
                    url: format!("http://{}:18080{}", t.host, t.path),
                    status: 200,
                    title: Some(t.task_id.clone()),
                    main_text: None,
                    format: None,
                    fields: Some(fields),
                    script_marker: None,
                    rendered_page: None,
                    bytes: 64,
                }
            })
            .collect();
        let mut answers = BTreeMap::new();
        for t in &plan {
            answers.insert(
                t.task_id.clone(),
                serde_json::json!({ "task": t.task_id, "outcome": "verified", "findings": [] }),
            );
        }
        let exec = AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: RunTermination::TimedOut,
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 1.0,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                pages_fetched: 3,
                browser_launched: true,
                elapsed_ms: 1000.0,
                items,
                error: None,
                collie_actions: None,
                handler_calls: None,
                handled_mode: None,
                delivery_timing: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: Some("timed out".to_owned()),
        };
        let results = evaluate_scenario_witnesses(
            "collie-stealth-engine",
            crate::antibot_w8::W8_SCENARIO_NAME,
            &spec,
            &exec,
            None,
            None,
            Some(&answers),
        );
        assert!(
            !results.oracle_ok,
            "timed-out cold trial with ok=true out.json must never set oracle_ok=true"
        );
        assert!(
            !results.same_work_ok,
            "timed-out cold trial with ok=true out.json must never set same_work_ok=true"
        );
        let _ = comp;
    }
}
