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

pub(crate) mod cache;
pub mod collie;
mod ledger;
pub(crate) mod plan;
mod registry;
mod targets;
pub use crate::types::ShippedBinaryBuildInfo;
pub use targets::compute_targets_summary;
pub(crate) mod workload;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use serde::{Deserialize, Serialize};

use crate::adapter::{
    AdapterTrialExecution, AdapterTrialSpec, MeasuredTrial, WarmAdapterSession, build_competitor,
    run_cold_trial,
};
use crate::backend::HostBackend;
use crate::chrome::{
    CanonicalChrome, inject_canonical_chrome_env, inject_expected_chrome_version_spec,
};
use crate::competitor::{
    CompetitorManifest, CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor, PgoPolicy,
    ProfileMapping, default_registry_dir, default_workspace_root,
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
use crate::pgo::{default_committed_pgo_dir, disclose_profile_pgo, load_and_verify_pgo_manifest};
use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
use crate::schema::MicroError;
use crate::session::{
    HostSessionParams, discover_host_topology, native_backend, open_host_session,
    resolve_git_head_sha, write_pretty_json,
};
use crate::stats::{
    ClaimsManifest, PairedStatsConfig, PreRegisteredClaim, PrimaryMetric, StandingComparison,
    compare_campaign_claims,
};
use crate::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    PlannedBlockJoinKey, RedoInvalidationReason,
};
use crate::types::{
    CoreAssignment, ExecutionClass, HostError, HostFailureStatus, HostProbe, Metric, MissingReason,
    NetworkLatencyProfile, NetworkShaperMode, PageCacheMode, RunTermination, WorkloadKind,
};
use crate::validate::{apply_competitor_controls, build_smoke_spec_with_w8_options};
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

/// Default Layer 3 scenarios scheduled when [`CompareRequest::scenarios`] is empty,
/// aligned with Baseline 0 requirements (`foxhound -> raw`, `collie -> browser`,
/// plus `"polite"` and `"extraction"`).
pub const DEFAULT_COMPARE_SCENARIOS: [&str; 4] = ["raw", "polite", "extraction", "browser"];

/// Resolves the effective Layer 3 scenario list for a comparison run, falling back
/// to [`DEFAULT_COMPARE_SCENARIOS`] whenever `requested` is empty. The
/// realistic crawl expands small sites to reach a moved page, so it only
/// aliases raw when both would exercise the same graph.
#[must_use]
pub fn resolve_compare_scenarios(requested: &[String], pages: u64) -> Vec<String> {
    if requested.is_empty() {
        DEFAULT_COMPARE_SCENARIOS
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        let includes_raw = requested.iter().any(|scenario| scenario == "raw");
        let mut seen = BTreeSet::new();
        requested
            .iter()
            .map(|name| match name.as_str() {
                "realistic"
                    if includes_raw && pages >= crate::validate::REALISTIC_MIN_SMOKE_PAGES =>
                {
                    "raw"
                }
                "w8" => "w8-antibot",
                scenario => scenario,
            })
            .filter(|name| seen.insert(*name))
            .map(str::to_owned)
            .collect()
    }
}

/// Early-exit CLI flag invoked on shipped Collie/Foxhound executables to read
/// compile-time [`ShippedBinaryBuildInfo`] JSON (spec #4660, tickets #4716 and #4717).
pub const BUILD_INFO_JSON_FLAG: &str = "--build-info-json";

/// Cache only a successfully verified digest, scoped to one campaign or replay.
/// Verifying the manifest includes decompressing and hashing the entire profile.
#[derive(Default)]
pub(crate) struct HeldOutPgo {
    profdata_sha256: Option<String>,
}

impl HeldOutPgo {
    fn digest(&mut self) -> Result<&str, MicroError> {
        if let Some(ref digest) = self.profdata_sha256 {
            return Ok(digest);
        }
        let manifest =
            load_and_verify_pgo_manifest(&default_committed_pgo_dir()).map_err(|errors| {
                MicroError::InvalidArgument(format!(
                    "held-out PGO verification failed: {}",
                    errors.join("; ")
                ))
            })?;
        if manifest.target != crate::types::SHIPPED_LINUX_MUSL_TARGET {
            return Err(MicroError::InvalidArgument(format!(
                "held-out PGO target `{}` differs from the shipped target `{}`",
                manifest.target,
                crate::types::SHIPPED_LINUX_MUSL_TARGET
            )));
        }
        Ok(self.profdata_sha256.insert(manifest.profdata_sha256))
    }
}

impl ShippedBinaryBuildInfo {
    /// Collection and independent replay use the same release profile checks.
    pub(crate) fn validate_profile(
        &self,
        expected_head: &str,
        name: &str,
        axis: CompileAxis,
        profile: &ProfileMapping,
        pgo: &mut HeldOutPgo,
    ) -> Result<(), MicroError> {
        self.validate_release(expected_head, axis, pgo)?;
        let mismatch = |field: &str| {
            MicroError::InvalidArgument(format!(
                "`{}` {} profile {field} differs from the shipped binary",
                name,
                axis.label()
            ))
        };
        if profile.allocator != self.allocator {
            return Err(mismatch("allocator"));
        }
        if profile.symbol_ordering != self.symbol_ordering {
            return Err(mismatch("symbol_ordering"));
        }
        if (profile.pgo == PgoPolicy::HeldOut) != self.pgo_corpus_sha256.is_some() {
            return Err(mismatch("PGO policy"));
        }
        let training = match profile.pgo {
            PgoPolicy::None => "off",
            PgoPolicy::HeldOut => "held-out",
        };
        for (field, expected) in [
            ("GOODFETCH_BENCH_ALLOCATOR", self.allocator.as_str()),
            ("GOODFETCH_PGO", training),
        ] {
            if profile.env.get(field).is_some_and(|env| env != expected) {
                return Err(mismatch(field));
            }
        }
        Ok(())
    }

    fn validate_release(
        &self,
        expected_head: &str,
        axis: CompileAxis,
        pgo: &mut HeldOutPgo,
    ) -> Result<(), MicroError> {
        let refuse = |reason: &str| {
            MicroError::InvalidArgument(format!(
                "publishable compare refuses `--{}-bin`: {reason}",
                axis.label(),
            ))
        };
        if self.tree_dirty {
            return Err(refuse("dirty build (`tree_dirty == true`)"));
        }
        let head = expected_head.trim();
        if head.is_empty() || head == "unknown" || self.commit_sha != head {
            return Err(refuse(&format!(
                "commit_sha `{}` != HEAD `{head}`",
                self.commit_sha
            )));
        }
        if self.profile != "release" {
            return Err(refuse(&format!("non-release profile `{}`", self.profile)));
        }
        if self.target_triple != crate::types::SHIPPED_LINUX_MUSL_TARGET {
            return Err(refuse(&format!(
                "wrong target `{}` (expected `{}`)",
                self.target_triple,
                crate::types::SHIPPED_LINUX_MUSL_TARGET
            )));
        }
        if self.allocator != "mimalloc" {
            return Err(refuse(&format!(
                "allocator `{}` (expected `mimalloc`)",
                self.allocator
            )));
        }
        match (axis, self.pgo_corpus_sha256.as_deref()) {
            (CompileAxis::Base, Some(_)) => return Err(refuse("Base forbids PGO")),
            (CompileAxis::Peak, None) => return Err(refuse("Peak requires `pgo_corpus_sha256`")),
            (CompileAxis::Peak, Some(digest)) if digest != pgo.digest()? => {
                return Err(refuse(
                    "Peak `pgo_corpus_sha256` differs from the held-out profdata SHA-256",
                ));
            }
            _ => {}
        }
        if self.symbol_ordering != (axis == CompileAxis::Peak) {
            return Err(refuse(
                "symbol_ordering must be off for Base and on for Peak",
            ));
        }
        Ok(())
    }
}

/// Shipped executable identity from `--version` and `--build-info-json` (#4717).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedShippedBinary {
    /// Product reported by the executable, independent of its file name.
    pub product: Product,
    /// Product version reported by the executable.
    pub version: ProductVersion,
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

impl VerifiedShippedBinary {
    /// Check the selected build against the probed or recorded metadata.
    /// Replay never opens or executes a path from the report.
    pub(crate) fn validate_for_profile(
        &self,
        expected_head: &str,
        manifest: &CompetitorManifest,
        axis: CompileAxis,
        profile: &ProfileMapping,
        pgo: &mut HeldOutPgo,
    ) -> Result<(), MicroError> {
        self.require_product(&manifest.name, &manifest.version)?;
        if self.axis != axis {
            return Err(MicroError::InvalidArgument(format!(
                "`{}` shipped binary cannot represent `{}`",
                self.axis.label(),
                axis.label()
            )));
        }
        self.build_info
            .validate_profile(expected_head, &manifest.name, axis, profile, pgo)
    }

    fn require_product(&self, product: &str, version: &str) -> Result<(), MicroError> {
        if self.product.as_str() != product || self.version.as_str() != version {
            return Err(MicroError::InvalidArgument(format!(
                "`--{}-bin` reports `{} {}` (expected `{product} {version}`)",
                self.axis.label(),
                self.product.as_str(),
                self.version
            )));
        }
        Ok(())
    }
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

    /// Match each supplied executable to the Product selected for this campaign.
    pub(crate) fn require_product(
        &self,
        product: Product,
        version: &str,
    ) -> Result<(), MicroError> {
        for binary in self.base.iter().chain(&self.peak) {
            binary.require_product(product.as_str(), version)?;
        }
        Ok(())
    }

    fn verify_unchanged(&self) -> Result<(), MicroError> {
        for binary in self.base.iter().chain(&self.peak) {
            if shipped_binary_digest(&binary.path, binary.axis)? != binary.sha256 {
                return Err(MicroError::InvalidArgument(format!(
                    "`--{}-bin` executable `{}` changed after verification",
                    binary.axis.label(),
                    binary.path.display()
                )));
            }
        }
        Ok(())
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
                        "{} {} {} (profile={}, allocator={}, pgo={pgo_label}, symbol_ordering={}, dirty={})",
                        verified.product.as_str(),
                        verified.version,
                        verified.build_info.commit_sha,
                        verified.build_info.profile,
                        verified.build_info.allocator,
                        verified.build_info.symbol_ordering,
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

fn probe_shipped_binary(bin: &Path, flag: &str) -> Result<String, MicroError> {
    let output = Command::new(bin)
        .arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| {
            MicroError::InvalidArgument(format!(
                "failed to invoke `{}` {flag}: {err}",
                bin.display()
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MicroError::InvalidArgument(format!(
            "shipped binary `{}` {flag} exited with {}: {}",
            bin.display(),
            output.status,
            stderr.trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(|err| {
        MicroError::InvalidArgument(format!(
            "shipped binary `{}` {flag} emitted non-UTF-8 output: {err}",
            bin.display()
        ))
    })
}

// Foxhound can answer Collie requests. Only the executable's own Product
// identity distinguishes it from Collie when probing renamed binaries.
fn probe_shipped_product(bin: &Path) -> Result<(Product, ProductVersion), MicroError> {
    let output = probe_shipped_binary(bin, "--version")?;
    let invalid = || {
        MicroError::InvalidArgument(format!(
            "shipped binary `{}` returned an invalid Product or version from `--version`",
            bin.display()
        ))
    };
    let (name, version) = output.trim().split_once(' ').ok_or_else(invalid)?;
    let product = Product::ALL
        .into_iter()
        .find(|product| product.executable_name() == name)
        .ok_or_else(invalid)?;
    let version = ProductVersion::parse(version).map_err(|_| invalid())?;
    Ok((product, version))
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
    let stdout = probe_shipped_binary(bin, BUILD_INFO_JSON_FLAG)?;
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

/// Probes `bin` via `--version` and `--build-info-json`. Publishable runs require a
/// clean working tree (`tree_dirty == false`), `commit_sha == expected_head`,
/// release optimization profile, and compile-axis build metadata parity
/// (both use `mimalloc`, only `Peak` uses held-out PGO and symbol ordering).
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
    let mut pgo = HeldOutPgo::default();
    probe_binary_for_axis(bin, axis, expected_head, publishable.then_some(&mut pgo))
}

fn shipped_binary_digest(path: &Path, axis: CompileAxis) -> Result<String, MicroError> {
    crate::worker_freshness::sha256_file_prefixed(path).map_err(|error| {
        MicroError::InvalidArgument(format!(
            "cannot verify `--{}-bin` SHA-256 digest: {error}",
            axis.label()
        ))
    })
}

fn probe_binary_for_axis(
    bin: &Path,
    axis: CompileAxis,
    expected_head: &str,
    strict: Option<&mut HeldOutPgo>,
) -> Result<VerifiedShippedBinary, MicroError> {
    let canonical_bin = std::fs::canonicalize(bin).map_err(|err| {
        MicroError::InvalidArgument(format!(
            "failed to canonicalize `{}` shipped binary `{}`: {err}",
            axis.label(),
            bin.display()
        ))
    })?;
    let build_info = probe_shipped_binary_build_info(&canonical_bin)?;
    let (product, version) = probe_shipped_product(&canonical_bin)?;
    if let Some(pgo) = strict {
        build_info.validate_release(expected_head, axis, pgo)?;
    }
    let sha256 = shipped_binary_digest(&canonical_bin, axis)?;
    Ok(VerifiedShippedBinary {
        product,
        version,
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
/// probing, the Products or versions differ, or publishable verification fails.
pub fn verify_requested_shipped_binaries(
    base_bin: Option<&Path>,
    peak_bin: Option<&Path>,
    expected_head: &str,
    publishable: bool,
) -> Result<ShippedBinariesMetadata, MicroError> {
    let mut pgo = HeldOutPgo::default();
    probe_binary_pair(
        base_bin,
        peak_bin,
        expected_head,
        publishable.then_some(&mut pgo),
    )
}

fn probe_binary_pair(
    base_bin: Option<&Path>,
    peak_bin: Option<&Path>,
    expected_head: &str,
    mut strict: Option<&mut HeldOutPgo>,
) -> Result<ShippedBinariesMetadata, MicroError> {
    let mut probe =
        |path, axis| probe_binary_for_axis(path, axis, expected_head, strict.as_deref_mut());
    let base = base_bin
        .map(|path| probe(path, CompileAxis::Base))
        .transpose()?;
    let peak = peak_bin
        .map(|path| probe(path, CompileAxis::Peak))
        .transpose()?;
    if let (Some(base), Some(peak)) = (&base, &peak) {
        peak.require_product(base.product.as_str(), base.version.as_str())?;
        if strict.is_some() && (base.path == peak.path || base.sha256 == peak.sha256) {
            return Err(MicroError::InvalidArgument(format!(
                "publishable compare refuses undeclared binary reuse: `--base-bin` (`{}`, {}) and `--peak-bin` (`{}`, {}) share the same executable or content digest",
                base.path.display(),
                base.sha256,
                peak.path.display(),
                peak.sha256
            )));
        }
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
    /// Only trials from this adapter lifecycle may contribute.
    pub lifecycle: LifecycleKind,
    /// Allocator selected by the Spider manifest before observing results.
    pub spider_allocator: String,
    /// Requested worker ceiling used to select this cell.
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
            lifecycle: LifecycleKind::Warm,
            spider_allocator: "jemalloc".to_owned(),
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
    /// Configured worker ceiling at this size.
    pub concurrency: u32,
    /// Tagged Spider peak resident memory in bytes (`memory.peak`).
    pub spider_peak_memory_bytes: Metric<u64>,
    /// Median per-trial peak of summed PSS, distinct from a cgroup peak.
    pub spider_median_peak_sum_pss_bytes: Metric<u64>,
}

/// Paired medians against the best eligible primary rival on a named metric.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonTarget {
    /// Foxhound median for the exact same set of blocks.
    pub foxhound: f64,
    /// External primary implementation with the best qualifying median.
    pub rival: String,
    /// Build selected for the rival before seeing any results.
    pub rival_allocator: String,
    /// Median on the rival side, in the same units as Foxhound.
    pub rival_value: f64,
}

/// Summary figures consumed by `xtask::targets` (ADR 0134, #4449).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetsSummary {
    /// Explicit named cell to which all throughput and peak-memory figures are bound.
    pub cell: TargetsCell,
    /// Median rate between 10% and 90% of a verified crawl.
    pub steady_pages_per_sec: Metric<ComparisonTarget>,
    /// Median time from launching the process to its first site request.
    pub first_request_ms: Metric<ComparisonTarget>,
    /// Median per-trial peak of summed PSS over the matched Spider trials.
    pub spider_median_peak_sum_pss_bytes: Metric<u64>,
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
            steady_pages_per_sec: Metric::Missing(MissingReason::NoSamplesCollected {}),
            first_request_ms: Metric::Missing(MissingReason::NoSamplesCollected {}),
            spider_median_peak_sum_pss_bytes: Metric::Missing(MissingReason::NoSamplesCollected {}),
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
    /// Interleaved paired blocks `B`. The CLI defaults to the embedded calibration.
    pub blocks: u32,
    /// Discarded jobs per warm arm before Block 0. Zero makes warm results
    /// descriptive only. Cold jobs ignore this setting.
    pub warmup_iterations: u32,
    /// Pages per crawl scenario trial.
    pub pages: u64,
    /// Requested worker ceiling before profile and peer limits.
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
    /// Deterministic site and initial interleaving seed. Redo changes only the order.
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

/// A selected profile, recorded before capability filtering and warmup.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestedRivalProfile {
    /// Rival identifier from `competitor.toml`.
    pub rival: String,
    /// Scenario / family name (e.g. `"rendered"`).
    pub family: String,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Requested adapter lifecycle, including when it could not be provided.
    pub lifecycle: LifecycleKind,
}

/// Selection recorded before warmup, including adapters with no supported work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CampaignSelection {
    pub profiles: Vec<RequestedRivalProfile>,
    pub configuration_digests: BTreeMap<String, String>,
    pub descriptive_blocks: Vec<DescriptiveBlock>,
}

/// Exact arm inventory outside the family of statistical claims.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DescriptiveBlock {
    pub slot: PlannedBlockJoinKey,
    pub arm: String,
    pub product: String,
    pub allocator: Option<String>,
}

impl CampaignSelection {
    /// Each selected diagnostic block needs exactly one current attempt.
    /// Redo history and appended baselines are checked separately.
    pub(crate) fn matches_descriptive_blocks(&self, trials: &[Layer3TrialRecord]) -> bool {
        let mut planned: BTreeSet<_> = self.descriptive_blocks.iter().collect();
        if planned.len() != self.descriptive_blocks.len() {
            return false;
        }
        for row in trials {
            if row.is_descriptive()
                && RequestedRivalProfile::from_trial(row).is_some()
                && !planned.remove(&DescriptiveBlock {
                    slot: row.planned_block_join_key(),
                    arm: row.key.arm.clone(),
                    product: row.product.clone(),
                    allocator: row.key.allocator.clone(),
                })
            {
                return false;
            }
        }
        planned.is_empty()
    }
}

/// Unsupported rival recorded transparently in [`CompetitiveReport`] with its
/// capability-gap reason and strictly NO comparative speedup ratio or Standing (`#4778`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedRivalRecord {
    /// Exact profile requested in this campaign.
    #[serde(flatten)]
    pub profile: RequestedRivalProfile,
    /// Human-readable rival display name.
    pub display_name: String,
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
    if req.pages == 0
        || req.blocks == 0
        || req.concurrency == 0
        || req.trial_timeout.as_millis() == 0
    {
        return Err(MicroError::InvalidArgument(
            "pages, blocks, concurrency and trial timeout in milliseconds must be positive".into(),
        ));
    }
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

    req.check_output_paths()?;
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

    let selected = registry::select(
        &workspace_root,
        &registry_dir,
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
    let scenarios = resolve_compare_scenarios(&req.scenarios, req.pages);
    let participates = |comp: &LoadedCompetitor, compile, guarantee| {
        scenarios
            .iter()
            .any(|scenario| plan::supports(comp, req, scenario, compile, guarantee))
    };
    let selected_product = if req.base_bin.is_some() || req.peak_bin.is_some() {
        let mut eligible = selected.iter().filter_map(|comp| {
            let product = Product::ALL
                .into_iter()
                .find(|p| p.as_str() == comp.manifest.name)?;
            axes.iter()
                .any(|&(compile, guarantee)| participates(comp, compile, guarantee))
                .then_some((product, comp.manifest.version.as_str()))
        });
        let Some(product) = eligible.next() else {
            return Err(MicroError::InvalidArgument(
                "`--base-bin`/`--peak-bin` require an eligible Product (`foxhound` or `collie`)"
                    .to_owned(),
            ));
        };
        if eligible.next().is_some() {
            return Err(MicroError::InvalidArgument(
                "`--base-bin`/`--peak-bin` require one Product. Run `foxhound` and `collie` separately".to_owned(),
            ));
        }
        Some(product)
    } else {
        None
    };
    let (network_shaper, net_caps) = resolve_and_validate_wan_shaping(
        execution_class,
        req.network_profile,
        req.netem,
        &backend.capabilities(),
    )?;
    let mut strict = execution_class.publishable().then(HeldOutPgo::default);
    let shipped_binaries = probe_binary_pair(
        req.base_bin.as_deref(),
        req.peak_bin.as_deref(),
        &commit_sha,
        strict.as_mut(),
    )?;
    if let Some((product, version)) = selected_product {
        shipped_binaries.require_product(product, version)?;
    }
    if execution_class.publishable() {
        let first_party_needs_axis = |axis: CompileAxis| {
            selected.iter().any(|comp| {
                matches!(comp.manifest.name.as_str(), "foxhound" | "collie")
                    && axes.iter().any(|&(compile, guarantee)| {
                        compile == axis && participates(comp, compile, guarantee)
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
    let strict_commit = execution_class.publishable().then_some(commit_sha.as_str());
    let configuration_digests = registry::capture(&selected, strict_commit)?;
    let needs_canonical_chrome = axes.iter().any(|&(compile, guarantee)| {
        scenarios.iter().any(|scenario| {
            selected.iter().any(|comp| {
                plan::supports(comp, req, scenario, compile, guarantee)
                    && crate::validate::uses_chrome(comp, scenario, guarantee)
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
            if !participates(comp, compile, guarantee) {
                continue;
            }
            let has_base_for_guarantee = axes.contains(&(CompileAxis::Base, guarantee));
            for profile in
                comp.manifest
                    .resolve_cell_profiles(compile, guarantee, has_base_for_guarantee)
            {
                if let Some(pgo) = strict.as_mut()
                    && let Some(binary) = shipped_binaries.for_axis(compile)
                    && binary.product.as_str() == comp.manifest.name
                {
                    binary.validate_for_profile(
                        &commit_sha,
                        &comp.manifest,
                        compile,
                        &profile,
                        pgo,
                    )?;
                } else {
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
                }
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

    // A build command can replace a probed executable. Finish reading its
    // bytes before the host conditions the page cache for any trial.
    if strict_commit.is_some() {
        shipped_binaries.verify_unchanged()?;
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
        benchmark_observations: crate::validate::use_benchmark_observations(
            req.pages,
            scenarios.iter().map(String::as_str),
        ),
        pinned_cores: session_core_assignment
            .as_ref()
            .map_or_else(Vec::new, |c| c.proving_ground_cores.clone()),
        online_config: req.online_config.clone(),
    };
    let trial_order = ledger::TrialOrder::load(req)?;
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
    let mut warmup_iterations_discarded: u64 = 0;
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&trial_order.seed.to_le_bytes());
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
    let mut last_host_probe: Option<HostProbe> = None;

    let campaign = plan::PlanningContext {
        req,
        pg: &pg,
        shipped: &shipped_binaries,
        chrome: canonical_chrome.as_ref(),
        host: &host_identity.host_hard_hash,
        commit: &commit_sha,
    }
    .prepare(&selected, &axes, &scenarios, configuration_digests)?;

    let extraction_answers = if campaign
        .cells
        .iter()
        .any(|cell| matches!(cell.scenario.as_str(), "extraction" | "handled"))
    {
        let pages = req.pages.max(1);
        let answers = pg.get_json::<goodfetch_test_support::ArticleAnswers>(&format!(
            "{}/{pages}",
            goodfetch_test_support::ROUTES.article_answers
        ))?;
        if answers.pages.len() as u64 != pages {
            return Err(MicroError::InvalidArgument(format!(
                "incomplete /article-answers fixture for {pages} pages"
            )));
        }
        Some(answers)
    } else {
        None
    };

    for cell in &campaign.cells {
        let compile = cell.compile;
        let guarantee = cell.guarantee;
        let scenario = &cell.scenario;
        let scheduled_rows = &cell.rows;
        // Declare container run-label guards BEFORE warm_sessions so Rust's
        // reverse drop order closes adapter processes first and then
        // force-removes any surviving containers/pods on early `?` or panic.
        let mut warm_container_labels: BTreeMap<String, (String, ContainerRunLabelGuard)> =
            BTreeMap::new();
        let mut warm_sessions: BTreeMap<String, WarmAdapterSession> = BTreeMap::new();
        if req.lifecycle == LifecycleKind::Warm {
            for row in scheduled_rows {
                let comp = row.comp;
                let session_key = warm_session_key(&row.arm, &row.profile.allocator);
                let mut effective_profile = row.profile.clone();
                let container_scope = row.attempt_id(&trial_order.suffix("warm"));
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
                        return Err(interrupted_session(
                            req,
                            &mut new_records,
                            &session_key,
                            format!("warm startup: {err}"),
                        ));
                    }
                }
            }
        }

        let cell_records_start = new_records.len();
        // Policy history never crosses a Proving ground, workload, build,
        // allocator, or process. Matched trials start with empty caches.
        let mut policies = BTreeMap::<String, crate::witness::raw_visit::PoliteSession>::new();
        let mut verified_warmups = BTreeMap::<String, u32>::new();
        if req.lifecycle == LifecycleKind::Warm && req.warmup_iterations > 0 {
            for warmup_idx in 0..req.warmup_iterations {
                for row in scheduled_rows {
                    if let Err(err) = pg.reset_observations() {
                        return Err(close_warm_sessions(warm_sessions, err));
                    }
                    let warmup_attempt_id =
                        row.attempt_id(&trial_order.suffix(&format!("warmup{warmup_idx}")));
                    let began = Instant::now();
                    let MeasuredTrial {
                        execution: discarded,
                        teardown_error,
                    } = execute_trial_symmetric(
                        backend,
                        row,
                        &row.profile,
                        req.lifecycle,
                        &session_tool_cores,
                        &mut warm_sessions,
                        &warmup_attempt_id,
                    )
                    .map_err(|detail| {
                        interrupted_session(req, &mut new_records, &warmup_attempt_id, detail)
                    })?;
                    if let Some(detail) = interruption_reason(&discarded, teardown_error.as_deref())
                    {
                        return Err(interrupted_session(
                            req,
                            &mut new_records,
                            &warmup_attempt_id,
                            detail,
                        ));
                    }
                    warmup_iterations_discarded = warmup_iterations_discarded.saturating_add(1);
                    let key = warm_session_key(&row.arm, &row.profile.allocator);
                    let observations = pg.observations()?;
                    if workload::verified_warmup(
                        row.comp,
                        &row.arm,
                        &row.spec,
                        &discarded,
                        &TrialEvidence {
                            observations: Some(&observations),
                            extraction_answers: extraction_answers.as_ref(),
                            previous_policies: policies.get(&key).map(|cache| (cache, began)),
                            ..TrialEvidence::default()
                        },
                        row.descriptive_reason.is_some(),
                    ) {
                        *verified_warmups.entry(key.clone()).or_default() += 1;
                        if row.spec.tracks_policy_origins(req.lifecycle) {
                            policies.entry(key).or_default().learn(&observations, began);
                        }
                    }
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
                    return Err(close_warm_sessions(warm_sessions, MicroError::Host(err)));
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
                    host_identity = host_identity.invalidated(HostFailureStatus::InvalidatedHost);
                    let inv = session_invalidation.combine(&InvalidationState::InvalidatedHost {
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
                let row = &scheduled_rows[idx];
                let comp = row.comp;
                let arm_name = &row.arm;
                let spec = &row.spec;
                if let Err(err) = pg.reset_observations() {
                    return Err(close_warm_sessions(warm_sessions, err));
                }
                let mut effective_profile = row.profile.clone();
                let attempt_id = row.attempt_id(&trial_order.suffix(&format!("b{block}")));
                let cold_container_guard = if req.lifecycle == LifecycleKind::Cold {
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
                let began = Instant::now();
                let MeasuredTrial {
                    execution: exec,
                    teardown_error,
                } = execute_trial_symmetric(
                    backend,
                    row,
                    &effective_profile,
                    req.lifecycle,
                    &block_cores,
                    &mut warm_sessions,
                    &attempt_id,
                )
                .map_err(|detail| {
                    interrupted_session(req, &mut new_records, &attempt_id, detail)
                })?;
                let wall_ms = exec.usage.wall_seconds * 1000.0;
                if !wall_ms.is_finite() || wall_ms <= 0.0 {
                    return Err(interrupted_session(
                        req,
                        &mut new_records,
                        &attempt_id,
                        format!("invalid measurement window: {wall_ms} ms"),
                    ));
                }
                let obs = pg.observations().ok();
                let w8_oracle_answers = crate::antibot_w8::is_w8_scenario(scenario).then(|| {
                    let exited_ok =
                        matches!(exec.termination, RunTermination::Exited { code: Some(0) });
                    let (adapter_ok, items) = exec.output.as_ref().map_or((false, &[][..]), |o| {
                        (exited_ok && o.ok, o.items.as_slice())
                    });
                    crate::witness::antibot_w8::query_live_proving_ground_w8_oracle(
                        &pg, arm_name, spec, adapter_ok, items,
                    )
                });
                let policy_key = warm_session_key(arm_name, &effective_profile.allocator);
                let mut record = build_trial_record_with_allocator(
                    req,
                    &commit_sha,
                    &host_identity,
                    comp,
                    arm_name,
                    scenario,
                    compile,
                    guarantee,
                    trial_order.attempt(block, &attempt_id),
                    spec,
                    &exec,
                    TrialEvidence {
                        teardown_error: teardown_error.as_deref(),
                        observations: obs.as_ref(),
                        extraction_answers: extraction_answers.as_ref(),
                        w8_oracle_answers: w8_oracle_answers.as_ref(),
                        verified_warmups: verified_warmups.get(&policy_key).copied().unwrap_or(0),
                        previous_policies: policies.get(&policy_key).map(|cache| (cache, began)),
                    },
                    &block_invalidation,
                    Some(&effective_profile.allocator),
                );
                if let Some(proof) = &mut record.provenance {
                    row.cache.record(proof);
                }
                if let Some(reason) = &row.descriptive_reason {
                    record.key.settings_profile =
                        Some(crate::types::descriptive_profile(guarantee.label()));
                    if let Some(provenance) = &mut record.provenance {
                        provenance.descriptive_reason = Some(reason.clone());
                    }
                }
                if spec.tracks_policy_origins(req.lifecycle)
                    && record.same_work_ok
                    && record.oracle_ok
                    && let Some(obs) = &obs
                {
                    policies.entry(policy_key).or_default().learn(obs, began);
                }
                if let Some(guard) = cold_container_guard {
                    verify_and_propagate_surviving_containers(
                        std::slice::from_mut(&mut record),
                        &comp.manifest.name,
                        LifecycleKind::Cold,
                        guard,
                    );
                }
                new_records.push(record);
                if let Some(detail) = interruption_reason(&exec, teardown_error.as_deref()) {
                    return Err(interrupted_session(
                        req,
                        &mut new_records,
                        &attempt_id,
                        detail,
                    ));
                }

                let done_in_block = pos + 1;
                let is_mid_or_post =
                    mid_checkpoint == Some(done_in_block) || done_in_block == order.len();
                if is_mid_or_post {
                    let probe =
                        match probe_mid_block_for_class(backend, execution_class, &req.quiet_cores)
                        {
                            Ok(probe) => probe,
                            Err(err) => {
                                return Err(close_warm_sessions(
                                    warm_sessions,
                                    MicroError::Host(err),
                                ));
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
                            return Err(close_warm_sessions(
                                warm_sessions,
                                MicroError::Host(host_err),
                            ));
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
            let survivors = warm.close().map_err(|error| {
                interrupted_session(req, &mut new_records, &session_key, error.to_string())
            })?;
            if survivors > 0 {
                for record in &mut new_records[cell_records_start..] {
                    if warm_session_key(
                        &record.key.arm,
                        record.key.allocator.as_deref().unwrap_or_default(),
                    ) == session_key
                    {
                        let product = record.product.clone();
                        propagate_warm_close_orphans(
                            std::slice::from_mut(record),
                            &product,
                            survivors,
                        );
                    }
                }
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
        invalidate_mislabeled_lifecycle_records(&mut new_records[cell_records_start..]);
    }

    if strict_commit.is_some() {
        shipped_binaries.verify_unchanged()?;
        if registry::capture(&selected, strict_commit)? != campaign.selection.configuration_digests
        {
            return Err(MicroError::InvalidArgument(
                "adapter configuration changed during comparison".into(),
            ));
        }
    }
    if !campaign.selection.matches_descriptive_blocks(&new_records) {
        return Err(MicroError::InvalidArgument(
            "descriptive attempts differ from the predeclared schedule".into(),
        ));
    }
    let final_records = trial_order.finish(req, new_records)?;

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&final_records, &rate_card)?;
    let stats_cfg = PairedStatsConfig::confirmatory("foxhound")
        .with_execution_class(execution_class)
        .with_rate_card(rate_card.clone());
    let manifest = campaign.manifest;
    let mut standings = if manifest.claims.is_empty() {
        Vec::new()
    } else {
        compare_campaign_claims(&final_records, &manifest, &stats_cfg)
            .map_err(|error| MicroError::InvalidArgument(format!("predeclared claims: {error}")))?
    };
    let targets_cell = TargetsCell {
        family: "raw".to_owned(),
        compile_axis: CompileAxis::Peak,
        guarantee_axis: GuaranteeAxis::Matched,
        network_profile: req.network_profile,
        site_pages: req.pages.max(1),
        lifecycle: req.lifecycle,
        spider_allocator: selected
            .iter()
            .find(|comp| comp.manifest.name == "spider")
            .and_then(|comp| comp.manifest.documented_primary_allocator("raw"))
            .unwrap_or_default()
            .to_owned(),
        concurrency: req.concurrency.max(1),
    };
    let collie_scenario =
        collie::build_collie_scenario_report(&final_records, collie_page_load_readings.as_ref());

    let defaults_settlement = Some(crate::witness::rendered::evaluate_defaults_settlement(
        execution_class,
        host_identity.is_publishable(),
        session_invalidation.reason(),
        last_host_probe.as_ref(),
    ));

    let calibrated = crate::stats::apply_campaign_calibration(
        &mut standings,
        req.blocks,
        &crate::calibration::load_builtin_calibration(),
    );
    let publishable = calibrated
        && !final_records.is_empty()
        && (!manifest.claims.is_empty()
            || final_records.iter().all(Layer3TrialRecord::is_descriptive))
        && execution_class.publishable()
        && host_identity.is_publishable()
        && !any_invalidation
        && !final_records
            .iter()
            .any(Layer3TrialRecord::invalidates_campaign);
    for standing in &mut standings {
        standing.publishable &= publishable;
    }
    let targets_summary = if publishable {
        compute_targets_summary(&views, &targets_cell, &final_records, &standings)
    } else {
        TargetsSummary {
            cell: targets_cell,
            ..TargetsSummary::default()
        }
    };

    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        commit: commit_sha,
        campaign: req.campaign.clone(),
        execution_class,
        publishable,
        host: host_identity,
        axes,
        rate_card,
        views,
        standings,
        claims_manifest: (!manifest.claims.is_empty()).then_some(manifest),
        unsupported_rivals: campaign.unsupported_rivals,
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

fn close_warm_sessions(
    warm_sessions: BTreeMap<String, WarmAdapterSession>,
    mut cause: MicroError,
) -> MicroError {
    for (brick, warm) in warm_sessions {
        if let Err(error) = warm.close() {
            cause = MicroError::WorkerFailed {
                brick,
                detail: format!("{cause}; closing warm session: {error}"),
            };
        }
    }
    cause
}

// The historic shared launcher selects Puppeteer unless a distinct
// Stagehand arm was requested. Keep its Core coverage under the real name.
pub(crate) fn canonical_competitor_name(name: &str) -> &str {
    if name.eq_ignore_ascii_case("puppeteer-stagehand") {
        "puppeteer"
    } else {
        crate::antibot_w8::w8_arm_base_competitor(name).unwrap_or(name)
    }
}

fn warm_session_key(comp_name: &str, allocator: &str) -> String {
    format!("{comp_name}:{allocator}")
}

fn execute_trial_symmetric(
    backend: &dyn HostBackend,
    row: &plan::PlannedRow<'_>,
    profile: &crate::competitor::ProfileMapping,
    lifecycle: LifecycleKind,
    pinned_cores: &[u32],
    warm_sessions: &mut BTreeMap<String, WarmAdapterSession>,
    attempt_id: &str,
) -> Result<MeasuredTrial, String> {
    let trial = match lifecycle {
        LifecycleKind::Cold => run_cold_trial(
            backend,
            row.comp,
            profile,
            &row.spec,
            row.cache
                .prepare(backend)
                .map_err(|error| error.to_string())?,
            pinned_cores,
        ),
        LifecycleKind::Warm => {
            let key = warm_session_key(&row.arm, &profile.allocator);
            warm_sessions
                .get_mut(&key)
                .ok_or_else(|| format!("no live warm session for {key}"))?
                .run_trial(backend, attempt_id, &row.spec)
        }
    };
    MeasuredTrial::retain(trial).map_err(|error| error.to_string())
}

// A well-formed negative product result is a real observation. A missing
// response or a killed process cannot execute any later warm samples.
// Failed teardown also stops the campaign after preserving the current job.
fn interruption_reason(exec: &AdapterTrialExecution, teardown: Option<&str>) -> Option<String> {
    let mut reason = (exec.lifecycle == LifecycleKind::Warm
        && (exec.output.is_none()
            || !matches!(exec.termination, RunTermination::Exited { code: Some(0) })))
    .then(|| {
        exec.diagnostic
            .clone()
            .unwrap_or_else(|| format!("warm session ended: {:?}", exec.termination))
    });
    if let Some(error) = teardown {
        append_failed_reason(&mut reason, error);
    }
    reason
}

fn interrupted_session(
    req: &CompareRequest,
    records: &mut [Layer3TrialRecord],
    id: &str,
    detail: String,
) -> MicroError {
    let breach = InvalidationState::InvalidatedOracle {
        reason: format!("campaign interrupted at {id}: {detail}"),
    };
    for rec in &mut *records {
        rec.invalidation = rec.invalidation.combine(&breach);
    }
    if !records.is_empty()
        && let Some(path) = req.evidence_path()
        && let Err(error) = ledger::write_ledger(&path.with_extension("partial.ndjson"), records)
    {
        return error;
    }
    MicroError::WorkerFailed {
        brick: id.to_owned(),
        detail,
    }
}

impl RequestedRivalProfile {
    /// Identify the selected tool behind an active arm, including allocator
    /// variants and descriptive controls. Historical baselines belong to
    /// their original campaign.
    #[must_use]
    pub fn from_trial(row: &Layer3TrialRecord) -> Option<Self> {
        if !row.is_active()
            || row.key.arm.ends_with("@previous")
            || row.is_descriptive_site_ledger()
        {
            return None;
        }
        let name = canonical_competitor_name(&row.product);
        let rival = crate::competitor::competitor_dir_candidates(name)
            .into_iter()
            .next()?;
        Some(Self {
            rival,
            family: if row.family == "w8" {
                "w8-antibot".into()
            } else {
                row.family.clone()
            },
            compile_axis: row.key.compile_axis,
            guarantee_axis: row.key.guarantee_axis,
            lifecycle: row.lifecycle,
        })
    }

    pub(crate) fn unsupported(
        &self,
        manifest: &crate::competitor::CompetitorManifest,
    ) -> Option<UnsupportedRivalRecord> {
        let capability = manifest.scenarios.get(&self.family);
        let reason = if !capability.is_some_and(|cap| cap.supported) {
            capability
                .and_then(|cap| cap.not_supported_reason.clone())
                .unwrap_or_else(|| {
                    format!(
                        "scenario `{}` is not supported by `{}`",
                        self.family, self.rival
                    )
                })
        } else if !manifest.lifecycles.contains(&self.lifecycle) {
            format!(
                "lifecycle `{}` is not supported by `{}`",
                self.lifecycle.label(),
                self.rival
            )
        } else if manifest
            .profiles
            .get(self.compile_axis, self.guarantee_axis)
            .is_none()
        {
            format!(
                "profile `{}-{}` is not configured for `{}`",
                self.compile_axis.label(),
                self.guarantee_axis.label(),
                self.rival
            )
        } else {
            return None;
        };
        Some(UnsupportedRivalRecord {
            profile: self.clone(),
            display_name: manifest.display_name.clone(),
            reason,
        })
    }
}

/// Keep the entire selection, including tools without a single executable cell.
fn collect_rival_profiles(
    selected: &[LoadedCompetitor],
    axes: &[(CompileAxis, GuaranteeAxis)],
    scenarios: &[String],
    lifecycle: LifecycleKind,
) -> (Vec<RequestedRivalProfile>, Vec<UnsupportedRivalRecord>) {
    let mut requested = Vec::new();
    let mut unsupported = Vec::new();
    for &(compile, guarantee) in axes {
        for scenario in scenarios {
            for comp in selected {
                let profile = RequestedRivalProfile {
                    rival: comp.manifest.name.clone(),
                    family: scenario.clone(),
                    compile_axis: compile,
                    guarantee_axis: guarantee,
                    lifecycle,
                };
                unsupported.extend(profile.unsupported(&comp.manifest));
                requested.push(profile);
            }
        }
    }
    (requested, unsupported)
}

/// Audit the declared boundary across all jobs of one adapter process.
/// An adapter cannot turn a fresh-browser contract into reuse by reporting reuse.
pub(crate) fn invalidate_mislabeled_lifecycle_records(
    cell_records: &mut [Layer3TrialRecord],
) -> bool {
    use crate::witness::rendered::{expected_lifetime_condition, verify_lifecycle_sequence};

    let mut groups = BTreeMap::<_, Vec<usize>>::new();
    for (idx, rec) in cell_records.iter().enumerate() {
        // A timeout or rejected request may never have reached browser launch.
        // Its full window and failed rank still count, without a fictitious launch.
        if rec.failed_before_browser_launch() {
            continue;
        }
        if matches!(rec.family.as_str(), "browser" | "rendered") {
            groups
                .entry((
                    rec.key.arm.clone(),
                    rec.key.allocator.clone(),
                    rec.lifecycle,
                ))
                .or_default()
                .push(idx);
        }
    }
    let mut any_invalidated = false;
    for ((arm, _, lifecycle), indices) in groups {
        let evidence: Vec<_> = indices
            .iter()
            .filter_map(|&idx| cell_records[idx].rendered_lifetime.as_ref())
            .collect();
        let boundary = expected_lifetime_condition(&arm, lifecycle);
        let mut verdict = verify_lifecycle_sequence(lifecycle, &evidence, boundary);
        if evidence.len() != indices.len() {
            verdict
                .violations
                .push("missing rendered_lifetime evidence".into());
        }
        if verdict.violations.is_empty() {
            continue;
        }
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
            invalidate_delivery(rec, &detail);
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
            invalidate_delivery(rec, reason);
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

fn invalidate_delivery(row: &mut Layer3TrialRecord, reason: &str) {
    row.same_work_ok = false;
    row.oracle_ok = false;
    row.verified_results = 0;
    if let Some(timing) = &mut row.delivery_timing {
        timing.steady_rate_per_sec = None;
    }
    append_failed_reason(&mut row.failed_reason, reason);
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
    scenario: &str,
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
            let violations = validate_container_pod_evidence(container_manifest, evidence, scenario);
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

#[derive(Default)]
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

#[derive(Clone, Copy, Default)]
struct TrialEvidence<'a> {
    teardown_error: Option<&'a str>,
    verified_warmups: u32,
    observations: Option<&'a serde_json::Value>,
    extraction_answers: Option<&'a goodfetch_test_support::ArticleAnswers>,
    w8_oracle_answers: Option<&'a BTreeMap<String, serde_json::Value>>,
    previous_policies: Option<(&'a crate::witness::raw_visit::PoliteSession, Instant)>,
}

fn browser_constraints(
    arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: Option<&serde_json::Value>,
    adapter_ok: bool,
    adapter_reported: u64,
) -> Option<ScenarioWitnessResults> {
    let browser_launched = exec.output.as_ref().is_some_and(|o| o.browser_launched);
    if matches!(scenario, "browser" | "rendered")
        && adapter_ok
        && let Some(output) = &exec.output
        && let Err(error) = crate::witness::browser::verify_browser_processes(
            arm_name,
            exec.lifecycle,
            spec,
            output,
        )
    {
        let eligibility = error.eligibility();
        return Some(ScenarioWitnessResults {
            false_success: if eligibility.is_eligible() {
                adapter_reported
            } else {
                0
            },
            verification_err: Some(error.to_string()),
            witness_eligibility: eligibility,
            ..ScenarioWitnessResults::default()
        });
    }
    if matches!(scenario, "auto" | "browser") {
        use crate::witness::browser::{
            BrowserEvidenceError, verify_adaptive_sampling, verify_page_load,
        };
        let error = exec.output.as_ref().and_then(|output| {
            if scenario == "browser" {
                verify_page_load(arm_name, spec, output, observations)
            } else {
                verify_adaptive_sampling(spec, output, observations)
            }
            .err()
        });
        let eligible = error.as_ref().map_or_else(
            crate::types::WitnessEligibility::default,
            BrowserEvidenceError::eligibility,
        );
        let matched = adapter_ok && error.is_none();
        let delivered = matched
            || (adapter_ok && matches!(error, Some(BrowserEvidenceError::IncompatibleProfile(_))));
        return Some(ScenarioWitnessResults {
            verified: if matched { spec.expected_pages } else { 0 },
            false_success: if adapter_ok && !delivered && eligible.is_eligible() {
                adapter_reported
            } else {
                0
            },
            same_work_ok: matched,
            oracle_ok: delivered,
            // A profile difference is recorded by witness_eligibility. Only
            // delivery failures belong in the trial's failed_reason.
            verification_err: error.filter(|_| !delivered).map(|err| err.to_string()),
            witness_eligibility: eligible,
            ..ScenarioWitnessResults::default()
        });
    }
    if browser_launched
        && (crate::types::is_raw_visit_scenario(scenario)
            || (scenario == "handled" && spec.guarantee_axis == GuaranteeAxis::Matched)
            || (scenario == "extraction" && arm_name != "collie" && arm_name != "collie@previous"))
    {
        return Some(ScenarioWitnessResults {
            false_success: if adapter_ok { adapter_reported } else { 0 },
            verification_err: Some(format!(
                "browser launched on HTTP-only scenario `{scenario}`"
            )),
            ..ScenarioWitnessResults::default()
        });
    }
    None
}

fn evaluate_job_witnesses(
    comp: &LoadedCompetitor,
    arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    evidence: &TrialEvidence<'_>,
) -> ScenarioWitnessResults {
    let mut result = evaluate_scenario_witnesses(arm_name, scenario, spec, exec, evidence);
    // Keep verified partial work, but never award a full delivery or a
    // successful warmup when an adapter also reported a false success.
    if result.false_success > 0 && result.verified >= spec.expected_pages {
        result.verified = 0;
    }
    let manifest = &comp.manifest;
    if let Some(job) = crate::witness::traffic::HttpJob::for_adapter(
        spec,
        &manifest.name,
        manifest.container.is_some(),
    ) && let Some(message) = job.discrepancy(
        exec.output.as_ref().and_then(|o| o.http_client.as_deref()),
        result.verified == spec.expected_pages,
    ) {
        result.verified = 0;
        result.same_work_ok = false;
        result.witness_eligibility = crate::types::WitnessEligibility::Ineligible {
            reason: message.to_owned(),
        };
        append_failed_reason(&mut result.verification_err, message);
    }
    result
}

fn evaluate_scenario_witnesses(
    arm_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    evidence: &TrialEvidence<'_>,
) -> ScenarioWitnessResults {
    let observations = evidence.observations;
    let output = exec.output.as_ref();
    let adapter_ok = matches!(exec.termination, RunTermination::Exited { code: Some(0) })
        && output.is_some_and(|o| o.ok);
    let adapter_reported = output.map_or(0, |o| o.pages_fetched);
    let adapter_items = output.map_or(&[][..], |o| o.items.as_slice());
    let collie_actions = output.and_then(|o| o.collie_actions.clone());
    if let Some(result) = browser_constraints(
        arm_name,
        scenario,
        spec,
        exec,
        observations,
        adapter_ok,
        adapter_reported,
    ) {
        return result;
    }
    if scenario == "extraction" {
        return evaluate_extraction_oracle(spec, exec, evidence, adapter_ok);
    }
    let handled_verdict = (scenario == "handled").then(|| {
        crate::witness::handled::verify_handled_trial(
            spec,
            adapter_ok,
            adapter_reported,
            adapter_items,
            observations,
            evidence.extraction_answers,
            output.and_then(|o| o.handler_calls),
        )
    });
    let rendered_verdict = evaluate_rendered_if_applicable(
        arm_name,
        scenario,
        spec,
        exec,
        adapter_ok,
        adapter_reported,
        observations,
    );
    let raw_visit_verdict = evaluate_raw_visit_if_applicable(
        scenario,
        spec,
        adapter_ok,
        adapter_reported,
        adapter_items,
        observations,
        evidence.previous_policies,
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
        evidence.w8_oracle_answers,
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
            scenario,
            adapter_ok,
            action_verdict.as_ref(),
            handled_verdict.as_ref(),
            rendered_verdict.as_ref(),
            raw_visit_verdict.as_ref(),
            w8_verdict.as_ref(),
        );
    ScenarioWitnessResults {
        verified,
        false_success,
        same_work_ok,
        oracle_ok,
        verification_err,
        witness_eligibility,
        extraction_f1: None,
        extraction_rouge_lsum: None,
        collie_actions,
        action_witness: action_verdict,
        antibot_w8: w8_verdict.map(|v| v.evidence),
    }
}

fn evaluate_rendered_if_applicable(
    arm: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    adapter_ok: bool,
    adapter_reported: u64,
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
                arm,
                spec,
                adapter_ok,
                reported_pages: adapter_reported,
                items: exec.output.as_ref().map_or(&[], |o| o.items.as_slice()),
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
        ledger::Attempt::fixture(block, attempt_id),
        spec,
        exec,
        TrialEvidence {
            observations,
            extraction_answers,
            ..TrialEvidence::default()
        },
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
    attempt: ledger::Attempt<'_>,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    evidence: TrialEvidence<'_>,
    invalidation: &InvalidationState,
    allocator_override: Option<&str>,
) -> Layer3TrialRecord {
    let w = evaluate_job_witnesses(comp, arm_name, scenario, spec, exec, &evidence);
    let wall_ms = exec.usage.wall_seconds * 1000.0;
    let key = build_trial_pairing_key(
        req,
        commit,
        host,
        comp,
        arm_name,
        scenario,
        compile,
        guarantee,
        attempt,
        spec,
        exec.lifecycle,
        allocator_override,
    );

    let (container_violations, container_survivors) =
        evaluate_container_pod_contract(comp, exec, scenario);
    let mut verified_results = w.verified;
    let mut same_work_ok = w.same_work_ok;
    let mut oracle_ok = w.oracle_ok;
    let mut failed_reason = resolve_trial_failed_reason(exec, w.verification_err);
    if let Some(error) = evidence.teardown_error {
        verified_results = 0;
        append_failed_reason(&mut failed_reason, error);
    }
    let surviving_children = exec.surviving_children.saturating_add(container_survivors);
    if !container_violations.is_empty() {
        verified_results = 0;
        same_work_ok = false;
        oracle_ok = false;
        append_failed_reason(&mut failed_reason, &container_violations.join("; "));
    }

    let delivery_timing = exec
        .output
        .as_ref()
        .and_then(|o| o.delivery_timing)
        .map(|timing| timing.with_verified_steady_rate(verified_results));
    let mut provenance = build_trial_provenance(
        spec,
        host,
        comp,
        arm_name,
        scenario,
        compile,
        guarantee,
        exec,
        allocator_override,
    );
    provenance.workload = Some(workload::capture(req, spec, exec, evidence));
    let invalidation = invalidation.with_preparation(provenance.workload.as_ref());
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
        invalidation,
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
        provenance: Some(provenance),
        antibot_w8: w.antibot_w8,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "provenance assembly gathers verified shipped binary, cache, sandbox, and guarantee metadata for one trial"
)]
fn build_trial_provenance(
    spec: &AdapterTrialSpec,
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
    let shipped_for_axis = shipped.for_axis(compile).filter(|_| first_party);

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
    let (requested_cache, executable_cache_evidence) =
        cache::probe_evidence(host.page_cache_mode, rendered_lt);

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
        .then(|| {
            let tier = guarantee.foxhound_fetch_tier(scenario);
            crate::types::DefaultPacingOverride {
                declared_delay_ms: Some(0),
                declared_domain_concurrency: Some(spec.concurrency),
                normal_work_preserved: tier == "auto",
                weakened_non_pacing_controls: (tier != "auto")
                    .then(|| format!("fetch.tier={tier}"))
                    .into_iter()
                    .collect(),
            }
        });

    crate::types::TrialProvenance {
        execution_class: Some(host.execution_class),
        descriptive_reason: None,
        workload: None,
        shipped_build: shipped_for_axis.map(|verified| {
            Box::new(crate::types::ShippedProductBuild {
                product: verified.product,
                version: verified.version.clone(),
                build_info: verified.build_info.clone(),
            })
        }),
        binary_target_triple,
        binary_path,
        binary_sha256,
        declared_shared_binary: first_party && shipped_for_axis.is_some(),
        used_linked_fallback,
        undeclared_binary_reuse: false,
        requested_executable_cache: Some(requested_cache),
        executable_cache_evidence,
        document_cache_state: exec
            .output
            .as_ref()
            .and_then(|output| output.http_client.as_deref())
            .and_then(|client| client.settings.document_cache),
        expected_browser_sandbox: (matches!(scenario, "browser" | "rendered")
            && crate::witness::rendered::RenderedExpectedContract::from_spec(spec).require_sandbox)
            .then_some(crate::types::SandboxCondition::Full),
        observed_browser_sandbox: rendered_lt.map(|lt| lt.sandbox.clone()),
        declared_guarantees,
        required_guarantees: plan::required_guarantees(scenario, &comp.manifest.name)
            .iter()
            .map(|g| g.label().to_owned())
            .collect(),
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
    attempt: ledger::Attempt<'_>,
    spec: &AdapterTrialSpec,
    lifecycle: LifecycleKind,
    allocator_override: Option<&str>,
) -> PairingKey {
    debug_assert_eq!(spec.scenario, scenario);
    let workload_digest = workload::digest(req, spec, lifecycle);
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
        run_id: attempt.invocation.to_owned(),
        host_id: host.host_hard_hash.clone(),
        workload_digest,
        workload_size: Some(spec.expected_pages),
        allocator,
        settings_profile: Some(guarantee.label().to_owned()),
        compile_axis: compile,
        guarantee_axis: guarantee,
        concurrency: spec.concurrency,
        block: attempt.block,
        task: "primary".to_owned(),
        arm: arm_name.to_owned(),
        attempt_id: attempt.id.to_owned(),
    }
}

fn evaluate_raw_visit_if_applicable(
    scenario: &str,
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    adapter_reported: u64,
    adapter_items: &[crate::adapter::AdapterItem],
    observations: Option<&serde_json::Value>,
    previous_policies: Option<(&crate::witness::raw_visit::PoliteSession, Instant)>,
) -> Option<crate::witness::raw_visit::RawVisitTrialVerdict> {
    if !crate::types::is_raw_visit_scenario(scenario) {
        return None;
    }
    Some(crate::witness::raw_visit::evaluate_raw_visit_with_cache(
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
        previous_policies,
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

fn evaluate_trial_verification(
    scenario: &str,
    adapter_ok: bool,
    action_verdict: Option<&collie::ActionTrialVerdict>,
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
        if v.delivery_ok && !v.ok() {
            return (0, 0, false, true, None);
        }
        return project_witness_verdict(
            adapter_ok,
            v.eligibility.is_eligible(),
            v.verified_pages,
            v.false_success_count,
            v.ok(),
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
    (
        0,
        0,
        false,
        false,
        Some(format!(
            "missing independent witness for scenario `{scenario}`"
        )),
    )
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

fn evaluate_extraction_oracle(
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    evidence: &TrialEvidence<'_>,
    adapter_ok: bool,
) -> ScenarioWitnessResults {
    let unavailable = |reason: String| ScenarioWitnessResults {
        verification_err: Some(reason.clone()),
        witness_eligibility: crate::types::WitnessEligibility::Ineligible { reason },
        ..ScenarioWitnessResults::default()
    };
    let Some(answers) = evidence
        .extraction_answers
        .filter(|a| a.pages.len() as u64 == spec.expected_pages)
    else {
        return unavailable("missing or incomplete /article-answers reference".into());
    };
    let format = match crate::witness::snapshot::ExtractionFormat::from_spec(spec) {
        Ok(value) => value,
        Err(err) => return unavailable(err.to_string()),
    };
    let server = crate::witness::raw_visit::verify_extraction_requests(spec, evidence.observations);
    if !server.ok {
        return ScenarioWitnessResults {
            verification_err: server.failure_reason,
            false_success: if adapter_ok && server.eligibility.is_eligible() {
                exec.output.as_ref().map_or(0, |o| o.pages_fetched)
            } else {
                0
            },
            witness_eligibility: server.eligibility,
            ..ScenarioWitnessResults::default()
        };
    }
    let Some(output) = &exec.output else {
        return ScenarioWitnessResults::default();
    };
    let report = crate::witness::snapshot::verify_article_delivery(
        &output.items,
        answers,
        spec.expected_pages,
        Some(format),
        &spec.seed_url,
    );
    let verified = if adapter_ok {
        output
            .pages_fetched
            .min(report.verified_pages)
            .min(server.verified_pages)
    } else {
        0
    };
    let exact = output.pages_fetched == spec.expected_pages;
    let passed = adapter_ok && exact && report.ok && verified == spec.expected_pages;
    let scored = report.matched_identities > 0 || output.ok;
    ScenarioWitnessResults {
        verified,
        false_success: if adapter_ok {
            output.pages_fetched.saturating_sub(verified)
        } else {
            0
        },
        same_work_ok: passed,
        oracle_ok: passed,
        verification_err: report.failure_reason.or_else(|| {
            (!exact).then(|| {
                format!(
                    "extraction reported {} page(s), expected {}",
                    output.pages_fetched, spec.expected_pages,
                )
            })
        }),
        extraction_f1: report.mean_f1.filter(|_| scored),
        extraction_rouge_lsum: report.mean_rouge_lsum.filter(|_| scored),
        ..ScenarioWitnessResults::default()
    }
}

fn complete_median(values: &mut [f64], trials: usize) -> Option<f64> {
    if values.is_empty() || values.len() != trials {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some(f64::midpoint(values[mid - 1], values[mid]))
    }
}

fn shuffle_indices(indices: &mut [usize], rng: &mut ChaCha20Rng) {
    for i in (1..indices.len()).rev() {
        // Reduce the draw before converting to usize so a 32-bit host uses
        // the same order. Discard the incomplete bucket to avoid modulo bias.
        let bound = i as u64 + 1;
        let threshold = bound.wrapping_neg() % bound;
        let mut draw = rng.next_u64();
        while draw < threshold {
            draw = rng.next_u64();
        }
        let j = usize::try_from(draw % bound).unwrap_or(i);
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
    use crate::competitor::{
        default_registry_dir, default_workspace_root, discover_competitors, load_competitor_dir,
    };
    use crate::session::format_utc_now;
    use crate::trial_schema::parse_ndjson;
    use crate::types::{
        HttpClientEvidence, NetworkShaperMode, OptimizationFlag, PgoDisclosure,
        RenderedLifetimeEvidence,
    };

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
        test_identity_for(ExecutionClass::DevIsolated)
    }

    fn test_identity_for(execution_class: ExecutionClass) -> HostIdentity {
        native_backend()
            .build_identity(&IdentityContext {
                allocator: "system".to_owned(),
                build_profile: "release".to_owned(),
                pgo: PgoDisclosure::Disabled,
                symbol_ordering: OptimizationFlag::Disabled,
                pinned_versions: BTreeMap::new(),
                execution_class,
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
        comp.manifest
            .profiles
            .get(CompileAxis::Peak, axis)
            .expect("Foxhound comparison profile");
        let mut spec = build_smoke_spec_with_w8_options(
            scenario,
            &pg,
            req.pages,
            CompileAxis::Peak,
            axis,
            req.trial_timeout,
            false,
        );
        apply_competitor_controls(&mut spec, &comp.manifest.name);
        let crawl = foxhound_settings_for_scenario(
            scenario,
            axis,
            "127.0.0.1",
            &[],
            req.concurrency,
            EngineTransportMode::Linked,
        );

        assert_eq!(
            crawl.settings_json["site_preferences"]["respect_robots_txt"],
            expected
        );
        assert_eq!(spec.respect_robots, expected);
    }

    #[rstest::rstest]
    #[case::not_counted(serde_json::Value::Null)]
    #[case::before_network(serde_json::json!(0))]
    #[case::partial(serde_json::json!(2))]
    fn client_attempts_are_independent_of_site_arrivals(#[case] attempts: serde_json::Value) {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("crawlee-js"), &ws)
            .expect("registry");
        let mut req = test_compare_request(ws, "crawlee-js", "raw", 2, 42);
        req.concurrency = 4;
        let pg = ProvingGroundHandle::connect("127.0.0.1:18080".parse().unwrap());
        let mut spec = crate::validate::build_smoke_spec(
            "raw",
            &pg,
            2,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        spec.concurrency = 4;
        let payload = serde_json::json!({
            "ok": false,
            "browser_launched": false,
            "error": "job stopped",
            "http_client": {
                "page_attempts": attempts,
                "budget_rejections": 1,
                "settings": {
                    "worker_limit": 4,
                    "page_budget": 2,
                    "request_timeout_ms": 1500,
                    "retry_limit": 0,
                    "transport_retry_limit": null,
                    "client_scope": "job",
                    "policy_scope": "disabled",
                    "document_cache": "bypassed"
                }
            }
        });
        let exec = AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            launch_unix_micros: None,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage {
                wall_seconds: 0.5,
                ..crate::types::ProcessTreeUsage::default()
            },
            surviving_children: 0,
            output: Some(serde_json::from_value(payload.clone()).unwrap()),
            diagnostic: None,
        };
        let row = build_trial_record(
            &req,
            "abc123",
            &test_host_identity(),
            &comp,
            "crawlee-js",
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "dispatch",
            &spec,
            &exec,
            Some(&serde_json::json!({"requests": [], "unrecorded_requests": 0})),
            None,
            &InvalidationState::Valid,
        );
        let data = serde_json::to_value(&row).unwrap();
        let work = &data["provenance"]["workload"];
        assert_eq!(work["http_client"], payload["http_client"]);
        assert_eq!(work["traffic"]["total_requests"], 0);
        assert_eq!(data["provenance"]["document_cache_state"], "bypassed");
        assert_eq!(row.verified_results, 0);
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
            launch_unix_micros: None,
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
                http_client: None,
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

    #[rstest::rstest]
    #[case::warm(LifecycleKind::Warm, false)]
    #[case::cold(LifecycleKind::Cold, true)]
    fn redo_keeps_the_effective_warmup_protocol(
        #[case] lifecycle: LifecycleKind,
        #[case] equivalent: bool,
    ) {
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 123);
        req.lifecycle = lifecycle;
        let (spec, _) = test_minimal_ok_spec_and_exec();
        let digest = workload::digest(&req, &spec, lifecycle);
        req.warmup_iterations = 1;
        assert_eq!(
            digest == workload::digest(&req, &spec, lifecycle),
            equivalent
        );
    }

    #[rstest::rstest]
    #[case::task(|s: &mut AdapterTrialSpec, _: &mut CompareRequest| {
        *s = test_collie_guard_off_spec(&["one", "three"]);
    }, false)]
    #[case::force(|s: &mut AdapterTrialSpec, _: &mut CompareRequest| {
        s.extra.insert("force".into(), serde_json::json!(false));
    }, false)]
    #[case::timeout(|s: &mut AdapterTrialSpec, _: &mut CompareRequest| s.timeout_ms += 1, false)]
    #[case::action_deadline(|s: &mut AdapterTrialSpec, _: &mut CompareRequest| {
        s.extra.insert("action_timeout_ms".into(), serde_json::json!(10));
    }, false)]
    #[case::deployment(|s: &mut AdapterTrialSpec, _: &mut CompareRequest| {
        s.seed_url = s.seed_url.replace(":8080", ":9000");
        s.proving_ground_addr = "127.0.0.1:9000".into();
        s.extra.insert("shipped_bin".into(), serde_json::json!("/unrelated/path"));
    }, true)]
    #[case::seed(|_: &mut AdapterTrialSpec, r: &mut CompareRequest| r.seed += 1, false)]
    fn pairing_uses_the_effective_action_workload(
        #[case] change: fn(&mut AdapterTrialSpec, &mut CompareRequest),
        #[case] unchanged: bool,
    ) {
        let ws = default_workspace_root();
        let comp =
            load_competitor_dir(&default_registry_dir(&ws).join("collie"), &ws).expect("collie");
        let mut req = test_compare_request(ws, "collie", "collie", 1000, 123);
        let mut spec = test_collie_guard_off_spec(&["one", "two"]);
        let host = crate::identity::tests::sample_identity();
        let key = |spec: &AdapterTrialSpec, req: &CompareRequest| {
            let (_, mut exec) = test_minimal_ok_spec_and_exec();
            exec.lifecycle = req.lifecycle;
            build_trial_record(
                req,
                "commit",
                &host,
                &comp,
                collie::COLLIE_GUARD_OFF_ARM,
                "collie",
                spec.compile_axis,
                spec.guarantee_axis,
                0,
                "test",
                spec,
                &exec,
                None,
                None,
                &InvalidationState::Valid,
            )
            .key
        };
        let original = key(&spec, &req);
        assert_eq!(original.workload_size, Some(2));
        change(&mut spec, &mut req);
        let changed = key(&spec, &req);
        assert_eq!(changed.workload_size, Some(2));
        assert_eq!(
            original.workload_digest == changed.workload_digest,
            unchanged
        );
    }

    #[test]
    fn only_diagnostic_oracle_errors_are_local_to_a_descriptive_row() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("foxhound");
        let req = test_compare_request(ws, "foxhound", "raw", 1, 123);
        let (spec, _) = test_minimal_ok_spec_and_exec();
        let mut row = make_passing_warm_trial(&req, &test_host_identity(), &comp, &spec, "one");
        row.invalidation = InvalidationState::InvalidatedOracle {
            reason: "missing lifecycle".into(),
        };
        assert!(row.invalidates_campaign());
        row.key.settings_profile = Some("descriptive/matched".into());
        assert!(!row.invalidates_campaign());
        row.surviving_children = 1;
        assert!(row.invalidates_campaign());
        row.surviving_children = 0;
        row.invalidation = InvalidationState::InvalidatedNetwork {
            reason: "transport".into(),
        };
        assert!(row.invalidates_campaign());
        row.invalidation = InvalidationState::InvalidatedHost {
            reason: "pressure".into(),
        };
        assert!(row.invalidates_campaign());
        row.archived = true;
        assert!(!row.invalidates_campaign());
    }

    #[rstest::rstest]
    #[case::visit("raw", false, &["fetch.tier=http"])]
    #[case::extraction("extraction", false, &["fetch.tier=http"])]
    #[case::rendered("rendered", false, &["fetch.tier=browser"])]
    #[case::automatic("auto", true, &[])]
    #[case::sdk("handled", true, &[])]
    fn default_provenance_identifies_forced_fetch_tiers_without_mislabeling_batch(
        #[case] scenario: &str,
        #[case] preserved: bool,
        #[case] tiers: &[&str],
    ) {
        let (mut spec, exec) = test_minimal_ok_spec_and_exec();
        spec.guarantee_axis = GuaranteeAxis::Default;
        spec.scenario = scenario.into();
        let row = captured_record(
            "foxhound",
            &spec,
            exec,
            &serde_json::json!({"requests":[]}),
            None,
        );
        let disclosed = row
            .provenance
            .unwrap()
            .default_pacing_override
            .expect("pacing");
        assert_eq!(disclosed.declared_domain_concurrency, Some(1));
        assert_eq!(disclosed.normal_work_preserved, preserved);
        assert_eq!(disclosed.weakened_non_pacing_controls, tiers);
    }

    #[test]
    fn trial_provenance_keeps_exploratory_and_measured_work_distinct() {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("foxhound");
        let req = test_compare_request(ws, "foxhound", "raw", 99, 123);
        let (spec, _) = test_minimal_ok_spec_and_exec();
        let mut row = make_passing_warm_trial(&req, &test_host_identity(), &comp, &spec, "one");
        assert!(!row.is_descriptive());
        let provenance = row.provenance.as_mut().expect("provenance");
        let workload = provenance.workload.as_ref().expect("workload");
        let wire = serde_json::to_value(workload).unwrap();
        assert_eq!(wire["adapter_reported_browser_launch"], false);
        assert_eq!(workload.inputs.requested_pages, 99);
        assert_eq!(workload.inputs.timeout_ms, spec.timeout_ms);
        assert_eq!(workload.inputs.seed, 123);
        assert_eq!(row.key.workload_size, Some(1));
        provenance.descriptive_reason = Some("no matching peer".into());
        assert!(row.is_descriptive());
        let decoded: Layer3TrialRecord =
            serde_json::from_slice(&serde_json::to_vec(&row).expect("serialize trial"))
                .expect("read trial");
        assert_eq!(decoded.provenance, row.provenance);
        row.provenance = None;
        row.key.settings_profile = Some("descriptive/matched".into());
        assert!(row.is_descriptive());
    }

    #[rstest::rstest]
    #[case::recent(1, serde_json::json!(["polite-1.localhost"]))]
    #[case::expired(24, serde_json::Value::Null)]
    fn warm_default_records_the_prior_policy_only_for_a_fresh_origin(
        #[case] age_hours: u64,
        #[case] expected_origins: serde_json::Value,
    ) {
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "polite", 1, 123);
        req.lifecycle = LifecycleKind::Warm;
        let (mut spec, exec) = test_minimal_ok_spec_and_exec();
        spec.scenario = "polite".into();
        spec.seed_url = "http://polite-1.localhost:8080/sites/1/1".into();
        spec.respect_robots = true;
        spec.guarantee_axis = GuaranteeAxis::Default;
        let mut history = crate::witness::raw_visit::PoliteSession::default();
        let start = goodfetch_engine::clock::Clock::system().now().into_std();
        history.learn(
            &serde_json::json!({"requests": [
                test_observed_request(1, "polite-1.localhost:8080", "/robots.txt", 200),
                test_observed_request(2, "polite-2.localhost:8080", "/robots.txt", 200)
            ]}),
            start,
        );
        let obs = serde_json::json!({"requests": [
            test_observed_request(1, "polite-1.localhost:8080", "/sites/1/1", 200)
        ]});
        let work = workload::capture(
            &req,
            &spec,
            &exec,
            TrialEvidence {
                observations: Some(&obs),
                previous_policies: Some((
                    &history,
                    start + std::time::Duration::from_hours(age_hours),
                )),
                ..TrialEvidence::default()
            },
        );
        let value = serde_json::to_value(work.traffic).unwrap();
        assert_eq!(value["prior_policy_origins"], expected_origins);
    }

    #[test]
    fn site_traffic_matches_at_the_observation_threshold() {
        use crate::witness::traffic::site_traffic;
        let mut overlap = test_observed_request(1, "raw.localhost:88", "/robots.txt", 200);
        overlap["timing"]["answered_microseconds"] = 220.into();
        let full = serde_json::json!({"requests": [
            overlap, test_observed_request(2, "raw.localhost:88", "/sites/1/1", 200),
            test_observed_request(3, "other.localhost:88", "/sites/1/1", 404)
        ]});
        let counters = serde_json::json!({
            "mode": "benchmark_counters", "total_requests": 3, "case_requests": 2, "peak_inflight": 2, "hosts": {
                "raw.localhost": {"requests": 2, "robots_requests": 1, "peak_inflight": 2},
                "other.localhost": {"requests": 1, "robots_requests": 0, "peak_inflight": 1}
            }
        });
        let traffic = site_traffic(&full, None).expect("complete request log");
        assert_eq!(traffic.total_requests, 3);
        assert_eq!(traffic.peak_inflight, Some(2));
        assert_eq!(traffic.robots_by_host.len(), 1);
        assert_eq!(traffic.requests_by_host["raw.localhost"], 2);
        let reported = serde_json::to_value(&traffic).unwrap();
        assert_eq!(reported["case_requests"], 2);
        assert_eq!(reported["peak_inflight_by_host"]["raw.localhost"], 2);
        assert_eq!(reported["peak_inflight_by_host"]["other.localhost"], 1);
        assert_eq!(Some(traffic), site_traffic(&counters, None));
        assert_eq!(None, site_traffic(&serde_json::json!({}), None));
    }

    #[test]
    fn compare_plans_matched_concurrency_and_excludes_controls_before_warmup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .expect("exe")
            .to_string_lossy()
            .into_owned();
        let raw = "[scenarios.raw]\nsupported = true\nguarantees = [\"no-browser-on-http\"]";
        write_mock_competitor_with_scenarios(
            &registry,
            "foxhound",
            &["cold"],
            std::slice::from_ref(&exe),
            raw,
        );
        write_mock_competitor_with_scenarios(
            &registry,
            "parallel",
            &["cold"],
            std::slice::from_ref(&exe),
            raw,
        );
        write_mock_competitor_with_scenarios(
            &registry,
            "serial",
            &["cold"],
            std::slice::from_ref(&exe),
            &format!("{raw}\nmax_concurrency = 1"),
        );
        write_mock_competitor(&registry, "missing-guarantee", &["cold"], &[exe]);
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", 99, 123);
        req.competitors.extend([
            "serial".into(),
            "parallel".into(),
            "missing-guarantee".into(),
        ]);
        req.concurrency = 4;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("parity.lock"));
        req.ndjson_out = Some(dir.path().join("trials.ndjson"));
        let report = run_competitive_campaign_with_backend(&req, &backend).expect("campaign");
        let manifest = report
            .claims_manifest
            .as_ref()
            .expect("predeclared claim list");
        let plan: ClaimsManifest = serde_json::from_slice(
            &std::fs::read(dir.path().join("trials.claims.json")).expect("frozen plan"),
        )
        .expect("readable manifest");
        assert_eq!(plan, *manifest);
        let selection: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("trials.profiles.json")).unwrap(),
        )
        .unwrap();
        let program = dir.path().join("registry/parallel");
        let digest = crate::publication_inputs::compute_competitor_config_digest(&program).unwrap();
        assert_eq!(selection["configuration_digests"]["parallel"], digest);
        let matched: BTreeSet<_> = plan
            .claims
            .iter()
            .map(|c| {
                assert_eq!(c.candidate_arm, "foxhound");
                assert_eq!(c.guarantee_axis, GuaranteeAxis::Matched);
                (c.rival_arm.as_str(), c.concurrency)
            })
            .collect();
        assert_eq!(matched, BTreeSet::from([("serial", 1), ("parallel", 4)]));
        assert_eq!(report.standings.len(), plan.claims.len());
        let trials =
            parse_ndjson(&std::fs::read_to_string(req.ndjson_out.unwrap()).expect("trials"))
                .expect("NDJSON");
        let planned = selection["descriptive_blocks"].as_array().unwrap();
        assert_eq!(
            planned.len(),
            trials.iter().filter(|row| row.is_descriptive()).count()
        );
        assert!(planned.iter().any(|entry| {
            entry["arm"] == "missing-guarantee"
                && entry["slot"]["concurrency"] == 4
                && entry["slot"]["block"] == 0
                && entry["slot"]["settings_profile"] == "descriptive/matched"
        }));
        assert!(
            planned
                .iter()
                .any(|entry| { entry["arm"] == "serial" && entry["slot"]["concurrency"] == 1 })
        );
        let mut ids = BTreeSet::new();
        for row in &trials {
            assert!(ids.insert(&row.key.attempt_id), "duplicate attempt id");
            if row.key.arm == "serial" {
                assert_eq!(row.key.concurrency, 1);
            }
            if row.key.arm == "missing-guarantee"
                || row.key.guarantee_axis == GuaranteeAxis::Default
            {
                assert!(row.is_descriptive());
            }
        }
        for claim in plan.claims {
            let peers = trials
                .iter()
                .filter(|row| {
                    row.key.compile_axis == claim.compile_axis
                        && row.key.guarantee_axis == claim.guarantee_axis
                        && row.key.concurrency == claim.concurrency
                        && claim.workload_digest.as_ref() == Some(&row.key.workload_digest)
                        && !row.is_descriptive()
                })
                .count();
            assert_eq!(peers, 2);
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
            launch_unix_micros: None,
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
                http_client: None,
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
            launch_unix_micros: None,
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
                http_client: None,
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
    fn redo_keeps_the_site_and_changes_only_the_order_seed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let ledger = dir.path().join("trials.ndjson");
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let raw = "[scenarios.raw]\nsupported = true\nguarantees = [\"no-browser-on-http\"]";
        write_mock_competitor_with_scenarios(
            &registry,
            "foxhound",
            &["cold"],
            std::slice::from_ref(&exe),
            raw,
        );
        write_mock_competitor_with_scenarios(&registry, "parallel", &["cold"], &[exe], raw);
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", 11, 91);
        req.competitors.push("parallel".into());
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("redo.lock"));
        req.ndjson_out = Some(ledger.clone());
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let original = run_competitive_campaign_with_backend(&req, &backend).unwrap();
        req.redo_ledger = Some(ledger.clone());
        req.ndjson_out = None;
        req.redo_reason = Some(RedoInvalidationReason::InfrastructureFault);
        // This scenario has no capable tool, so the claims and measured cells
        // alone cannot reveal that the requested comparison changed.
        req.scenarios.push("browser".into());
        let changed = run_competitive_campaign_with_backend(&req, &backend).unwrap_err();
        assert!(matches!(changed, MicroError::InvalidArgument(_)));
        req.scenarios.pop();
        // A reader of the previous generation can remain open across replacement.
        let prior = std::fs::File::open(&ledger).unwrap();
        let redo = run_competitive_campaign_with_backend(&req, &backend).unwrap();
        let prior_records = parse_ndjson(&std::io::read_to_string(prior).unwrap()).unwrap();
        assert_eq!(prior_records.len(), original.total_trial_records);
        assert!(prior_records.iter().all(Layer3TrialRecord::is_active));
        assert_eq!(original.claims_manifest, redo.claims_manifest);
        let rows = parse_ndjson(&std::fs::read_to_string(ledger).unwrap()).unwrap();
        let mut attempts = BTreeSet::new();
        let mut seeds = BTreeSet::new();
        assert_eq!(rows.len(), 2 * original.total_trial_records);
        let runs: BTreeSet<_> = rows
            .iter()
            .map(|row| (&row.key.run_id, row.redo_generation))
            .collect();
        assert_eq!(runs.len(), 2);
        assert_ne!(
            runs.first().unwrap().0,
            runs.last().unwrap().0,
            "a seed is not an invocation"
        );
        for row in &rows {
            let workload = row.provenance.as_ref().unwrap().workload.as_ref().unwrap();
            assert_eq!(workload.inputs.seed, 91);
            if row.is_active() {
                let seed = row.redo_seed.expect("redo must record the shuffle seed");
                assert_ne!(seed, req.seed);
                seeds.insert(seed);
                assert_eq!(row.redo_generation, 1);
            }
            assert!(
                attempts.insert(&row.key.attempt_id),
                "attempt IDs must include the redo generation"
            );
        }
        assert_eq!(seeds.len(), 1);
    }

    #[rstest::rstest]
    #[case::ledger("trials.ndjson")]
    #[case::plan("trials.claims.json")]
    #[case::selection("trials.profiles.json")]
    #[case::partial("trials.partial.ndjson")]
    #[case::relative("./trials.ndjson")]
    fn compare_rejects_aliased_evidence_files_before_starting(#[case] report: &str) {
        let dir = tempfile::tempdir().unwrap();
        let mut req =
            test_compare_request(default_workspace_root(), "missing-adapter", "raw", 1, 1);
        req.ndjson_out = Some(dir.path().join("trials.ndjson"));
        req.json_out = Some(dir.path().join(report));
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let error = run_competitive_campaign_with_backend(&req, &backend).unwrap_err();
        assert!(matches!(error, MicroError::InvalidArgument(_)));
        assert_eq!(backend.probe_count(), 0);
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn compare_request_rejects_redo_without_typed_reason() {
        let mut req = test_compare_request(default_workspace_root(), "spider", "raw", 10, 1);
        req.redo_ledger = Some(PathBuf::from("nonexistent-ledger.ndjson"));
        req.redo_reason = None;
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("--redo without --redo-reason must fail closed");
        assert!(matches!(err, MicroError::InvalidArgument(_)));
        assert_eq!(backend.probe_count(), 0);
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
            launch_unix_micros: None,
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
                http_client: None,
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
        assert!((fx_view.completion_rate.expect("valid cell") - 0.0).abs() < 1e-12);
        assert_eq!(sp_view.blocks_completed, 1);
        assert!((sp_view.completion_rate.expect("valid cell") - 1.0).abs() < 1e-12);
    }

    struct MockCompareBackend {
        probes: Vec<crate::types::HostProbe>,
        observed_seconds: f64,
        probe_calls: std::sync::atomic::AtomicUsize,
        recorded_pinned_cores: tokio::sync::Mutex<Vec<Vec<u32>>>,
        cache_requests: tokio::sync::Mutex<Vec<(PathBuf, PageCacheMode)>>,
        refuse_cache_for: Option<PathBuf>,
        replace_during_dispatch: Option<PathBuf>,
        cgroup_v2_available: bool,
        canonical_chrome_error: Option<String>,
    }

    impl MockCompareBackend {
        fn new(probes: Vec<crate::types::HostProbe>) -> Self {
            Self {
                probes,
                observed_seconds: 0.01,
                probe_calls: std::sync::atomic::AtomicUsize::new(0),
                recorded_pinned_cores: tokio::sync::Mutex::new(Vec::new()),
                cache_requests: tokio::sync::Mutex::new(Vec::new()),
                refuse_cache_for: None,
                replace_during_dispatch: None,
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

        fn probe_count(&self) -> usize {
            self.probe_calls.load(std::sync::atomic::Ordering::SeqCst)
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
            executable: &Path,
            mode: PageCacheMode,
        ) -> Result<(), crate::types::HostError> {
            self.cache_requests
                .blocking_lock()
                .push((executable.to_owned(), mode));
            if self.refuse_cache_for.as_deref() == Some(executable) {
                return Err(HostError::ExecutionFailed {
                    detail: "fixture refused executable cache request".to_owned(),
                });
            }
            Ok(())
        }

        fn run_workload(
            &self,
            spec: &crate::types::CommandSpec,
        ) -> Result<crate::types::WorkloadRun, crate::types::HostError> {
            self.prepare_page_cache(&spec.program, spec.page_cache)?;
            self.recorded_pinned_cores
                .blocking_lock()
                .push(spec.pinned_cores.clone());
            if let Some(path) = &self.replace_during_dispatch {
                let mut script = std::fs::read(path).expect("shipped executable");
                script.extend_from_slice(b"\n# rebuilt\n");
                std::fs::write(path, script).expect("change executable without changing its flags");
            }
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
                    http_client: None,
                };
                let encoded = serde_json::to_vec(&payload).expect("encode mock output");
                std::fs::write(out_path, encoded).expect("write mock out.json");
            }
            Ok(crate::types::WorkloadRun {
                launch_unix_micros: None,
                termination: RunTermination::Exited { code: Some(0) },
                usage: crate::types::ProcessTreeUsage {
                    wall_seconds: self.observed_seconds,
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

    // A strict campaign must read the program back at the exact recorded revision.
    fn pin_test_workspace(root: &Path) -> PathBuf {
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(root)
                .args(["-c", "core.autocrlf=false"])
                .args([
                    "-c",
                    "user.name=Test Signer",
                    "-c",
                    "user.email=test@example.com",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "."]);
        git(&["commit", "-s", "--quiet", "-m", "Pin synthetic adapters"]);
        root.to_path_buf()
    }

    #[rstest::rstest]
    #[case::untracked_program("sdks/typescript/foxhound/src/handler.ts", true)]
    #[case::changed_entry("sdks/typescript/foxhound/src/index.ts", true)]
    #[case::shared_client("sdks/typescript/collie-client/src/index.ts", true)]
    #[case::lock("pnpm-lock.yaml", true)]
    #[case::docs("docs/readme.md", false)]
    fn strict_handler_checks_the_runtime_sdk_sources(#[case] file: &str, #[case] reject: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let registry = default_registry_dir(root);
        write_mock_competitor_with_scenarios(
            &registry,
            "foxhound",
            &["cold"],
            &["runner".into()],
            "[scenarios.handled]\nsupported = true\nguarantees = []",
        );
        let entry = root.join("sdks/typescript/foxhound/src/index.ts");
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        std::fs::write(&entry, "export const message = 'pinned';").unwrap();
        let sha = resolve_git_head_sha(&pin_test_workspace(root));
        let comp = load_competitor_dir(&registry.join("foxhound"), root).unwrap();
        assert!(registry::capture(std::slice::from_ref(&comp), Some(&sha)).is_ok());
        let changed = root.join(file);
        std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
        std::fs::write(changed, "changed").unwrap();
        let captured = registry::capture(&[comp], Some(&sha));
        if reject {
            assert!(matches!(captured, Err(MicroError::InvalidArgument(_))));
        } else {
            assert_eq!(captured.unwrap().len(), 1);
        }
    }

    #[rstest::rstest]
    #[case::original(None, true)]
    #[case::version_only(Some("competitor.toml"), false)]
    #[case::lock_only(Some("Cargo.lock"), false)]
    #[case::different_program(Some("adapter.rs"), false)]
    #[case::alternative_registry(Some("registry"), false)]
    fn strict_campaign_rejects_an_adapter_that_differs_from_its_source(
        #[case] change: Option<&str>,
        #[case] accepted: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = default_registry_dir(root).join("example");
        write_mock_competitor(
            &default_registry_dir(root),
            "example",
            &["cold"],
            &["runner".into()],
        );
        let manifest = dir.join("competitor.toml");
        let text = std::fs::read_to_string(&manifest).unwrap().replace(
            "lockfile = \"competitor.toml\"",
            "lockfile = \"Cargo.lock\"",
        );
        std::fs::write(&manifest, &text).unwrap();
        std::fs::write(dir.join("Cargo.lock"), "pin = 1\n").unwrap();
        std::fs::write(dir.join("licenses.toml"), "package = []\n").unwrap();
        std::fs::write(dir.join("adapter.rs"), "fn main() {}\n").unwrap();

        let tree = resolve_git_head_sha(&pin_test_workspace(root));

        let mut selected = dir.clone();
        match change {
            Some("competitor.toml") => {
                std::fs::write(&manifest, text.replace("0.0.0", "0.0.1")).unwrap();
            }
            Some("registry") => {
                let other = root.join("other");
                std::fs::create_dir(&other).unwrap();
                selected = other.join("example");
                std::fs::rename(dir, &selected).unwrap();
            }
            Some(file) => std::fs::write(dir.join(file), "changed").unwrap(),
            None => (),
        }
        let comp = load_competitor_dir(&selected, root).unwrap();
        let result = registry::capture(&[comp], Some(&tree));
        if accepted {
            assert_eq!(result.unwrap().len(), 1);
        } else {
            assert!(matches!(result, Err(MicroError::InvalidArgument(_))));
        }
    }

    #[rstest::rstest]
    #[case::missing(0.0)]
    #[case::negative(-1.0)]
    #[case::nonfinite(f64::NAN)]
    #[case::overflow(f64::MAX)]
    fn compare_refuses_to_invent_a_measured_window(#[case] seconds: f64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-cold", &["cold"], &[exe]);
        let mut backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        backend.observed_seconds = seconds;
        let mut req = test_compare_request(default_workspace_root(), "mock-cold", "raw", 1, 44);
        req.lifecycle = LifecycleKind::Cold;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare.lock"));
        req.ndjson_out = Some(dir.path().join("trials.ndjson"));
        let result = run_competitive_campaign_with_backend(&req, &backend);
        assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
        assert_eq!(backend.recorded_cores().len(), 1);
        assert!(!dir.path().join("trials.partial.ndjson").exists());
        assert!(!req.ndjson_out.unwrap().exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_raw_cold_crawls_condition_the_launcher_before_every_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let registry = default_registry_dir(dir.path());
        let launcher = std::env::current_exe().unwrap();
        write_mock_competitor(
            &registry,
            "mock-cold",
            &["cold"],
            &[launcher.display().to_string()],
        );
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req =
            test_compare_request(pin_test_workspace(dir.path()), "mock-cold", "raw", 1, 44);
        req.allow_dev_slot = false;
        req.blocks = 2;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare.lock"));
        req.ndjson_out = Some(dir.path().join("trials.ndjson"));

        run_competitive_campaign_with_backend(&req, &backend).unwrap();

        let records =
            parse_ndjson(&std::fs::read_to_string(req.ndjson_out.unwrap()).unwrap()).unwrap();
        assert_eq!(records.len(), 6);
        assert_eq!(
            *backend.cache_requests.blocking_lock(),
            vec![(launcher, PageCacheMode::Cold); 6]
        );
        for mut row in records {
            workload::verify_recorded(&row).unwrap();
            let proof = row.provenance.as_mut().unwrap();
            assert_eq!(proof.requested_executable_cache, Some(PageCacheMode::Cold));
            assert_eq!(
                proof.executable_cache_evidence,
                crate::types::ExecutableCacheEvidence::Verified {
                    applied: PageCacheMode::Cold,
                    method: "posix_fadvise_dontneed".to_owned()
                }
            );
            let work = proof.workload.as_mut().unwrap();
            assert_eq!(work.inputs.controls["executable_page_cache"], "cold");
            work.inputs.controls.remove("executable_page_cache");
            assert!(workload::verify_recorded(&row).is_err());
        }
    }

    #[rstest::rstest]
    #[case::development("scrapy", "raw", LifecycleKind::Cold, true)]
    #[case::warm("foxhound", "raw", LifecycleKind::Warm, false)]
    #[case::other_scenario("foxhound", "rendered", LifecycleKind::Cold, false)]
    #[case::container("firecrawl", "raw", LifecycleKind::Cold, false)]
    #[case::local_container("firecrawl-local", "raw", LifecycleKind::Cold, false)]
    #[case::service("webclaw", "raw", LifecycleKind::Cold, false)]
    fn executable_cache_stays_unchanged_outside_direct_strict_cold_raw(
        #[case] tool: &str,
        #[case] scenario: &str,
        #[case] lifecycle: LifecycleKind,
        #[case] dev: bool,
    ) {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join(tool), &ws).unwrap();
        let mut req = test_compare_request(ws, tool, scenario, 1, 44);
        req.lifecycle = lifecycle;
        req.allow_dev_slot = dev;
        let mut spec = article_test_spec(scenario, false);
        let profile = comp
            .manifest
            .profiles
            .get(spec.compile_axis, spec.guarantee_axis)
            .unwrap();
        let plan = cache::CachePlan::for_trial(&req, &comp, profile, &mut spec, None).unwrap();
        let backend = MockCompareBackend::new(Vec::new());
        assert_eq!(plan.prepare(&backend).unwrap(), PageCacheMode::Unchanged);
        assert!(backend.cache_requests.blocking_lock().is_empty());
        assert!(!spec.extra.contains_key("executable_page_cache"));
    }

    #[cfg(target_os = "linux")]
    #[rstest::rstest]
    #[case::selected(false, None, 6)]
    #[case::missing(true, None, 0)]
    #[case::interpreter_refused(false, Some("interpreter"), 1)]
    #[case::launcher_refused(false, Some("launcher"), 2)]
    fn strict_raw_cold_crawls_condition_the_interpreter_selected_by_uv(
        #[case] missing: bool,
        #[case] refused: Option<&str>,
        #[case] request_count: usize,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let registry = default_registry_dir(dir.path());
        let launcher = dir.path().join("uv");
        let interpreter = if missing {
            dir.path().join("missing")
        } else {
            std::env::current_exe().unwrap()
        };
        write_stub_script(
            &launcher,
            r#"#!/bin/sh
[ "$1" = run ] && [ "$2" = --project ] && [ "$3" = "$PWD" ] || exit 1
[ "$4" = --no-sync ] && [ "$5" = python ] && [ "$8" = -c ] || exit 2
printf '%s\n' "$FIXTURE_INTERPRETER"
"#,
        );
        write_mock_competitor_with_scenarios(
            &registry,
            "mock-uv",
            &["cold"],
            &[
                launcher.display().to_string(),
                "run".into(),
                "--project".into(),
                "{dir}".into(),
                "--no-sync".into(),
                "python".into(),
                "{dir}/adapter.py".into(),
            ],
            &format!(
                "[scenarios.raw]\nsupported = true\nguarantees = []\n[run_cmd.env]\nFIXTURE_INTERPRETER = {:?}",
                interpreter.display().to_string()
            ),
        );
        let manifest = registry.join("mock-uv/competitor.toml");
        let source = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            manifest,
            source.replace("ecosystem = \"rust\"", "ecosystem = \"python\""),
        )
        .unwrap();
        let mut backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        backend.refuse_cache_for = refused.map(|which| {
            if which == "launcher" {
                launcher.clone()
            } else {
                interpreter.clone()
            }
        });
        let mut req = test_compare_request(pin_test_workspace(dir.path()), "mock-uv", "raw", 1, 44);
        req.allow_dev_slot = false;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare.lock"));

        let result = run_competitive_campaign_with_backend(&req, &backend);
        let requests = backend.cache_requests.blocking_lock();
        assert_eq!(requests.len(), request_count);
        if missing {
            assert!(matches!(result, Err(MicroError::InvalidArgument(_))));
            assert_eq!(backend.recorded_cores(), Vec::<Vec<u32>>::new());
            return;
        }
        if let Some(path) = backend.refuse_cache_for.as_ref() {
            assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
            assert_eq!(requests.first().unwrap().0, interpreter);
            assert_eq!(&requests.last().unwrap().0, path);
            assert_eq!(backend.recorded_cores(), Vec::<Vec<u32>>::new());
            return;
        }
        result.unwrap();
        for pair in requests.as_chunks::<2>().0 {
            assert_eq!(pair[0], (interpreter.clone(), PageCacheMode::Cold));
            assert_eq!(pair[1], (launcher.clone(), PageCacheMode::Cold));
        }
    }

    #[cfg(unix)]
    fn strict_raw_request(
        dir: &Path,
        launcher: &Path,
        edit: impl FnOnce(&mut CompetitorManifest),
    ) -> CompareRequest {
        let ws = default_workspace_root();
        let mut manifest = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws)
            .expect("Foxhound manifest")
            .manifest;
        manifest.run_cmd.default = vec![launcher.display().to_string()];
        edit(&mut manifest);
        manifest.lockfile = "competitor.toml".to_owned();
        let registry = default_registry_dir(dir);
        let competitor = registry.join(&manifest.name);
        std::fs::create_dir_all(&competitor).expect("registry");
        std::fs::write(
            competitor.join("competitor.toml"),
            toml::to_string(&manifest).expect("serialize Foxhound manifest"),
        )
        .expect("write Foxhound manifest");
        let version = format!("goodfetch-foxhound {}", manifest.version);
        let ws = pin_test_workspace(dir);
        let commit = resolve_git_head_sha(&ws);
        let mut req = test_compare_request(ws, "foxhound", "raw", 1, 44);
        req.allow_dev_slot = false;
        req.base_bin = Some(write_stub_shipped_bin(
            dir,
            "base",
            &commit,
            CompileAxis::Base,
            &version,
        ));
        req.peak_bin = Some(write_stub_shipped_bin(
            dir,
            "peak",
            &commit,
            CompileAxis::Peak,
            &version,
        ));
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.join("compare.lock"));
        req
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case::allocator(CompileAxis::Base, |p: &mut ProfileMapping| p.allocator = "system".to_owned())]
    #[case::environment(CompileAxis::Base, |p: &mut ProfileMapping| {
        p.env.insert("GOODFETCH_BENCH_ALLOCATOR".to_owned(), "system".to_owned());
    })]
    #[case::ordering(CompileAxis::Peak, |p: &mut ProfileMapping| p.symbol_ordering = false)]
    #[case::training(CompileAxis::Peak, |p: &mut ProfileMapping| p.pgo = PgoPolicy::None)]
    #[case::training_environment(CompileAxis::Peak, |p: &mut ProfileMapping| {
        p.env.insert("GOODFETCH_PGO".to_owned(), "off".to_owned());
    })]
    fn strict_compare_requires_the_declared_profile_to_match_the_binary(
        #[case] axis: CompileAxis,
        #[case] edit: fn(&mut ProfileMapping),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = std::env::current_exe().expect("launcher");
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let req = strict_raw_request(dir.path(), &launcher, |manifest| {
            let profiles = &mut manifest.profiles;
            let (default, matched) = match axis {
                CompileAxis::Base => (&mut profiles.base_default, &mut profiles.base_matched),
                CompileAxis::Peak => (&mut profiles.peak_default, &mut profiles.peak_matched),
            };
            edit(default.as_mut().expect("default profile"));
            edit(matched);
        });

        let result = run_competitive_campaign_with_backend(&req, &backend);

        assert!(matches!(result, Err(MicroError::InvalidArgument(_))));
        assert_eq!(backend.recorded_cores(), Vec::<Vec<u32>>::new());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_raw_cold_crawls_condition_the_shipped_engine_on_the_correct_axis() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = std::env::current_exe().unwrap();
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let req = strict_raw_request(dir.path(), &launcher, |_| {});
        let base = req.base_bin.clone().expect("Base");
        let peak = req.peak_bin.clone().expect("Peak");

        run_competitive_campaign_with_backend(&req, &backend).unwrap();

        assert_eq!(
            *backend.cache_requests.blocking_lock(),
            [
                (base, PageCacheMode::Cold),
                (launcher.clone(), PageCacheMode::Cold),
                (peak.clone(), PageCacheMode::Cold),
                (launcher.clone(), PageCacheMode::Cold),
                (peak, PageCacheMode::Cold),
                (launcher, PageCacheMode::Cold),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_compare_rejects_a_shipped_binary_changed_by_a_build_before_conditioning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = std::env::current_exe().expect("launcher");
        let req = strict_raw_request(dir.path(), &launcher, |manifest| {
            manifest.build_cmd.default = vec![
                "cp".into(),
                dir.path().join("peak").display().to_string(),
                dir.path().join("base").display().to_string(),
            ];
        });
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);

        let result = run_competitive_campaign_with_backend(&req, &backend).map(|_| ());

        assert_eq!(
            *backend.cache_requests.blocking_lock(),
            Vec::<(PathBuf, PageCacheMode)>::new()
        );
        assert!(matches!(result, Err(MicroError::InvalidArgument(_))));
        assert_eq!(backend.recorded_cores(), Vec::<Vec<u32>>::new());
        assert_eq!(
            std::fs::read(dir.path().join("base")).unwrap(),
            std::fs::read(dir.path().join("peak")).unwrap()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_compare_rejects_a_shipped_binary_changed_during_dispatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = std::env::current_exe().expect("launcher");
        let req = strict_raw_request(dir.path(), &launcher, |_| {});
        let mut backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        backend.replace_during_dispatch = req.peak_bin.clone();

        let result = run_competitive_campaign_with_backend(&req, &backend).map(|_| ());

        assert_eq!(backend.recorded_cores().len(), 3);
        assert!(
            matches!(
                result,
                Err(MicroError::InvalidArgument(ref detail)) if detail.contains("--peak-bin")
            ),
            "expected Peak executable mismatch, got {result:?}"
        );
    }

    #[test]
    fn compare_forwards_assigned_tool_cores_to_cold_adapter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = default_registry_dir(dir.path());
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-cold", &["cold"], &[exe]);

        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req =
            test_compare_request(pin_test_workspace(dir.path()), "mock-cold", "raw", 1, 4447);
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
        let registry = default_registry_dir(dir.path());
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
        let mut req =
            test_compare_request(pin_test_workspace(dir.path()), "mock-a", "raw", 1, 4447);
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
        let registry = default_registry_dir(dir.path());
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
        let mut req =
            test_compare_request(pin_test_workspace(dir.path()), "mock-a", "raw", 1, 4447);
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

    // The local shaper fixture multiplexes HTTP and short TCP DNS frames on
    // the same socket. It resolves every site name to the listener address.
    #[cfg(unix)]
    fn answer_site_lookup(stream: &mut std::net::TcpStream) {
        use std::io::{Read as _, Write as _};
        let mut frame = [0; 2];
        stream.read_exact(&mut frame).unwrap();
        let size = u16::from_be_bytes(frame);
        let mut reply = vec![0; usize::from(size)];
        stream.read_exact(&mut reply).unwrap();
        reply[2..4].copy_from_slice(&0x8180_u16.to_be_bytes());
        reply[6..8].copy_from_slice(&1_u16.to_be_bytes());
        // One A record for the name at the start of the question.
        reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4, 127, 0, 0, 1]);
        stream
            .write_all(&u16::try_from(reply.len()).unwrap().to_be_bytes())
            .unwrap();
        stream.write_all(&reply).unwrap();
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
                        let mut first = [0];
                        if stream.peek(&mut first).is_ok_and(|n| n == 1) && first[0] == 0 {
                            answer_site_lookup(&mut stream);
                            continue;
                        }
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
            "dns": addr.to_string(),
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
            let job = rec.provenance.as_ref().unwrap().workload.as_ref().unwrap();
            assert_eq!(job.inputs.controls["fixture_dns_verified"], true);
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
        use crate::validate::count_observed_200_requests;
        let obs = serde_json::json!({
            "mode": "benchmark_counters",
            "hosts": {
                "realistic.localhost": {
                    "requests": 1_005,
                    "case_requests": 1_000,
                    "case_200_requests": 1_000,
                    "statuses": { "200": 1_001, "404": 4 }
                },
                "rendered.localhost": {
                    "requests": 1_000,
                    "case_requests": 1_000,
                    "case_200_requests": 995,
                    "statuses": { "200": 995, "500": 5 }
                },
                "polite-1.localhost": {
                    "requests": 502,
                    "case_requests": 500,
                    "case_200_requests": 500,
                    "statuses": { "200": 501 }
                },
                "polite-2.localhost": {
                    "requests": 500,
                    "case_requests": 500,
                    "case_200_requests": 500,
                    "statuses": { "200": 500 }
                },
                "page-load.test": {
                    "requests": 10,
                    "case_requests": 8,
                    "case_200_requests": 8,
                    "statuses": { "200": 9 }
                },
                "click.actionability.test": {
                    "requests": 4,
                    "case_requests": 4,
                    "case_200_requests": 4,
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
            descriptive_reasons: BTreeSet::new(),
            job_constraints: None,
            http_client: None,
            allocator: (arm == "spider").then(|| cell.spider_allocator.clone()),
            concurrency: cell.concurrency,
            network_profile: cell.network_profile,
            arm: arm.to_owned(),
            blocks_total: 1,
            blocks_completed: 1,
            completion_rate: Some(1.0),
            descriptive_delivery: None,
            feasibility: crate::views::FeasibilityStatus::MeetsFloor,
            invalidation,
            rate_card_version: "goodfetch-rate-card.v1".to_owned(),
            view1_raw: crate::views::RawView {
                throughput_verified_per_sec: Some(throughput),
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
    fn targets_do_not_select_an_allocator_or_site_size_by_input_order() {
        let cell = TargetsCell {
            site_pages: 100,
            concurrency: 4,
            ..TargetsCell::default()
        };
        let mut primary = synthetic_view(
            &cell,
            "spider",
            11.0,
            Metric::Measured(100),
            InvalidationState::Valid,
        );
        primary.allocator = Some("jemalloc".to_owned());
        let mut secondary = primary.clone();
        secondary.allocator = Some("mimalloc".to_owned());
        secondary.view1_raw.throughput_verified_per_sec = Some(99.0);
        let mut larger = primary.clone();
        larger.workload_size = Some(10_000);
        larger.view1_raw.throughput_verified_per_sec = Some(33.0);
        let selected = compute_targets_summary(&[secondary, larger, primary], &cell, &[], &[]);
        assert_eq!(selected.spider_pages_per_sec, Metric::Measured(11.0));
    }

    #[rstest::rstest]
    #[case::raw("raw")]
    #[case::realistic("realistic")]
    #[case::polite("polite")]
    #[case::handled("handled")]
    #[case::extraction("extraction")]
    #[case::auto("auto")]
    #[case::rendered("rendered")]
    fn foxhound_limits_follow_the_shipped_governor(#[case] scenario: &str) {
        use goodfetch_protocol::governor::WorkKind;
        let ws = default_workspace_root();
        let fox = load_competitor_dir(&default_registry_dir(&ws).join("foxhound"), &ws).unwrap();
        let cap = fox.manifest.scenarios.get(scenario);
        let kind = if scenario == "rendered" {
            WorkKind::BrowserPage
        } else {
            WorkKind::Http
        };
        let shipped = (kind.ceiling().default)();
        assert_eq!(
            crate::validate::scenario_concurrency(scenario, u32::MAX, cap),
            u32::try_from(shipped.as_u64().unwrap()).unwrap()
        );
        assert_eq!(crate::validate::scenario_concurrency(scenario, 2, cap), 2);
    }

    fn fixture_campaign<'a>(
        req: &CompareRequest,
        selected: &'a [LoadedCompetitor],
        compile: CompileAxis,
    ) -> plan::CampaignPlan<'a> {
        let pg = ProvingGroundHandle::connect("127.0.0.1:18080".parse().unwrap());
        plan::PlanningContext {
            req,
            pg: &pg,
            shipped: &ShippedBinariesMetadata::default(),
            chrome: None,
            host: "test",
            commit: "abc",
        }
        .prepare(
            selected,
            &[(compile, GuaranteeAxis::Matched)],
            &req.scenarios,
            registry::capture(selected, None).unwrap(),
        )
        .unwrap()
    }

    fn full_registry(ws: &Path) -> Vec<LoadedCompetitor> {
        registry::select(ws, &default_registry_dir(ws), CampaignTier::Full, &[], &[])
            .expect("registry")
    }

    #[test]
    fn warm_jobs_without_a_previous_dispatch_are_observations_only() {
        let ws = default_workspace_root();
        let selected = full_registry(&ws);
        let mut req = test_compare_request(ws, "foxhound", "raw", 11, 100);
        req.lifecycle = LifecycleKind::Warm;
        req.warmup_iterations = 0;
        req.competitors.clear();
        let plan = fixture_campaign(&req, &selected, CompileAxis::Base);
        assert_eq!(plan.manifest.claims, []);
        assert_eq!(plan.manifest.planned_blocks, []);
        let peers = plan
            .cells
            .iter()
            .flat_map(|cell| &cell.rows)
            .filter(|row| matches!(row.arm.as_str(), "spider" | "foxhound"))
            .map(|row| (row.arm.as_str(), row.descriptive_reason.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(peers.len(), 2);
        assert!(peers.contains(&("spider", true)));
        assert!(peers.contains(&("foxhound", true)));
    }

    struct BrowserPeers {
        rendered: &'static [&'static str],
        browser: &'static [&'static str],
    }

    const COLD_PEERS: BrowserPeers = BrowserPeers {
        rendered: &["playwright", "puppeteer", "stagehand", "scrapy"],
        browser: &["playwright", "puppeteer", "stagehand"],
    };
    const WARM_PEERS: BrowserPeers = BrowserPeers {
        rendered: &["playwright", "puppeteer"],
        browser: &["stagehand"],
    };

    #[rstest::rstest]
    #[case::cold(LifecycleKind::Cold, 8, 8, 8, COLD_PEERS)]
    #[case::warm(LifecycleKind::Warm, 8, 8, 8, WARM_PEERS)]
    #[case::cold_over_product_caps(LifecycleKind::Cold, 256, 200, 32, COLD_PEERS)]
    #[case::warm_serial(LifecycleKind::Warm, 1, 1, 1, WARM_PEERS)]
    fn live_registry_predeclares_only_equivalent_peers(
        #[case] lifecycle: LifecycleKind,
        #[case] concurrency: u32,
        #[case] expected_http: u32,
        #[case] expected_rendered: u32,
        #[case] expected_peers: BrowserPeers,
    ) {
        let ws = default_workspace_root();
        let selected = full_registry(&ws);
        let mut req = test_compare_request(ws, "foxhound", "raw", 5, 4693);
        req.lifecycle = lifecycle;
        req.warmup_iterations = 1;
        req.competitors.clear();
        req.concurrency = concurrency;
        req.blocks = 2;
        let pg = ProvingGroundHandle::connect("127.0.0.1:18080".parse().expect("address"));
        let shipped = ShippedBinariesMetadata::default();
        let ctx = plan::PlanningContext {
            req: &req,
            pg: &pg,
            shipped: &shipped,
            chrome: None,
            host: "test",
            commit: "abc",
        };
        let scenarios = [
            "raw",
            "realistic",
            "polite",
            "handled",
            "extraction",
            "auto",
            "rendered",
            "browser",
            "collie",
        ]
        .map(str::to_owned);
        let plan = ctx
            .prepare(
                &selected,
                &selected_axis_pairs(true),
                &scenarios,
                registry::capture(&selected, None).unwrap(),
            )
            .expect("plan");
        let rows: Vec<_> = plan.cells.iter().flat_map(|cell| &cell.rows).collect();
        let ids: BTreeSet<_> = rows.iter().map(|row| row.attempt_id("b0")).collect();
        assert_eq!(ids.len(), rows.len());
        assert!(!rows.iter().any(|row| row.arm == "puppeteer-stagehand"));
        let arms: BTreeSet<_> = rows
            .iter()
            .map(|row| row.comp.manifest.name.as_str())
            .collect();
        assert_eq!(arms.len(), 23, "every non-alias manifest has work");
        assert_registry_methods(&rows);
        for row in rows {
            let peers = plan.manifest.claims.iter().any(|claim| {
                claim.compile_axis == row.spec.compile_axis
                    && claim.guarantee_axis == row.spec.guarantee_axis
                    && claim.family == row.spec.scenario
                    && claim.concurrency == row.spec.concurrency
                    && claim.workload_size == Some(row.spec.expected_pages)
                    && (claim.candidate_arm == row.arm || claim.rival_arm == row.arm)
            });
            assert_eq!(
                peers,
                row.descriptive_reason.is_none(),
                "{}",
                row.attempt_id("b0")
            );
            if row.spec.scenario == "browser" {
                assert_eq!((row.spec.expected_pages, row.spec.concurrency), (1, 1));
            }
            if row.spec.scenario == "collie" {
                assert_eq!(
                    row.spec.expected_pages,
                    collie::collie_actionability_tasks().len() as u64
                );
            }
            if row.spec.scenario == "realistic" {
                assert_eq!(row.spec.expected_pages, 7);
            }
            if row.comp.manifest.container.is_some()
                || row.arm == "camoufox"
                || row.spec.scenario == "auto"
            {
                assert!(!peers);
            }
        }
        let claims = &plan.manifest.claims;
        assert_registry_pairs(
            claims,
            lifecycle,
            expected_http,
            expected_rendered,
            &expected_peers,
        );
        let allocators = claims
            .iter()
            .filter(|c| c.family == "raw" && c.rival_arm == "spider")
            .filter_map(|c| c.rival_allocator.as_deref())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            allocators,
            BTreeSet::from(["system", "jemalloc", "mimalloc"])
        );
        let mut keys = BTreeSet::new();
        for block in &plan.manifest.planned_blocks {
            assert!(keys.insert(block));
        }
    }

    fn assert_registry_methods(rows: &[&plan::PlannedRow<'_>]) {
        use GuaranteeAxis::{Default, Matched};

        let methods: BTreeSet<_> = rows
            .iter()
            .filter(|row| row.spec.scenario == "extraction")
            .map(|row| {
                assert_eq!(row.spec.extra["format"], "text");
                (
                    row.arm.as_str(),
                    row.spec.guarantee_axis,
                    row.spec.extra["extraction_method"].as_str().unwrap(),
                )
            })
            .collect();
        let css = "title, article.item > p";
        let service = "service HTML, article paragraphs without ads";
        let expected = BTreeSet::from([
            ("collie", Default, "automatic"),
            ("collie", Matched, css),
            ("foxhound", Default, "automatic"),
            ("foxhound", Matched, css),
            ("crawlee-js", Matched, css),
            ("colly", Default, css),
            ("colly", Matched, css),
            ("crawl4ai", Default, css),
            ("crawl4ai", Matched, css),
            ("scrapling", Default, css),
            ("scrapling", Matched, css),
            ("firecrawl", Default, service),
            ("firecrawl", Matched, service),
            ("firecrawl-local", Default, service),
            ("firecrawl-local", Matched, service),
            ("webclaw", Default, service),
            ("webclaw", Matched, service),
        ]);
        assert_eq!(methods, expected);

        let identities: BTreeSet<_> = rows
            .iter()
            .filter(|row| row.spec.scenario == "rendered")
            .map(|row| {
                (
                    row.spec.guarantee_axis,
                    row.spec
                        .extra
                        .get("identity_profile")
                        .and_then(serde_json::Value::as_str),
                )
            })
            .collect();
        assert_eq!(
            identities,
            BTreeSet::from([(Matched, Some("shared_public_identity")), (Default, None),])
        );
    }

    fn assert_registry_pairs(
        claims: &[crate::stats::PreRegisteredClaim],
        lifecycle: LifecycleKind,
        http: u32,
        rendered: u32,
        peers: &BrowserPeers,
    ) {
        // Spider has two distinct Peak builds. Preserve multiplicity so a
        // repeated or absent build cannot disappear into a set of arm names.
        let base: &[&str] = &[
            "colly",
            "crawl4ai",
            "crawlee-js",
            "crawlee-py",
            "scrapling",
            "scrapy",
            "spider",
        ];
        let peak: &[&str] = &[
            "colly",
            "crawl4ai",
            "crawlee-js",
            "crawlee-py",
            "scrapling",
            "scrapy",
            "spider",
            "spider",
        ];
        let extract: &[&str] = &["colly", "crawl4ai", "crawlee-js", "scrapling"];
        let mut expected = Vec::new();
        for (family, arm, limit, ordinary, optimized) in [
            ("raw", "foxhound", http, base, peak),
            ("realistic", "foxhound", http, base, peak),
            ("handled", "foxhound", http, base, peak),
            ("polite", "foxhound", http, base, peak),
            ("extraction", "foxhound", http, extract, extract),
            (
                "rendered",
                "foxhound",
                rendered,
                peers.rendered,
                peers.rendered,
            ),
            ("browser", "collie", 1, peers.browser, peers.browser),
        ] {
            expected.extend(
                ordinary
                    .iter()
                    .map(|&rival| (family, arm, rival, CompileAxis::Base, limit)),
            );
            expected.extend(
                optimized
                    .iter()
                    .map(|&rival| (family, arm, rival, CompileAxis::Peak, limit)),
            );
        }
        let mut actual = claims
            .iter()
            .map(|c| {
                assert_eq!(c.guarantee_axis, GuaranteeAxis::Matched);
                assert_eq!(c.lifecycle, Some(lifecycle));
                (
                    c.family.as_str(),
                    c.candidate_arm.as_str(),
                    c.rival_arm.as_str(),
                    c.compile_axis,
                    c.concurrency,
                )
            })
            .collect::<Vec<_>>();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn peak_cold_plan_covers_the_raw_target_inventory() {
        let ws = default_workspace_root();
        let selected = full_registry(&ws);
        let mut req = test_compare_request(ws, "foxhound", "raw", 1_000, 4144);
        req.concurrency = 16;
        req.competitors.clear();
        let pg = ProvingGroundHandle::connect("127.0.0.1:18080".parse().unwrap());
        let plan = plan::PlanningContext {
            req: &req,
            pg: &pg,
            shipped: &ShippedBinariesMetadata::default(),
            chrome: None,
            host: "test",
            commit: "abc",
        }
        .prepare(
            &selected,
            &[(CompileAxis::Peak, GuaranteeAxis::Matched)],
            &req.scenarios,
            registry::capture(&selected, None).unwrap(),
        )
        .unwrap();

        let actual: BTreeMap<_, _> = plan
            .cells
            .iter()
            .flat_map(|cell| &cell.rows)
            .filter(|row| row.arm != "foxhound" && row.descriptive_reason.is_none())
            .filter(|row| row.spec.concurrency == 16 && row.spec.expected_pages == 1_000)
            .filter(|row| {
                row.comp
                    .manifest
                    .documented_primary_allocator("raw")
                    .is_none_or(|name| name == row.profile.allocator)
            })
            .map(|row| (row.arm.clone(), row.profile.allocator.clone()))
            .collect();
        let expected: BTreeMap<String, String> =
            toml::from_str(include_str!("../tests/fixtures/raw-target-peers.toml")).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn targets_never_match_an_exploratory_cell_or_combine_different_jobs() {
        let cell = TargetsCell {
            family: "raw".into(),
            site_pages: 10,
            concurrency: 4,
            ..TargetsCell::default()
        };
        let view = |arm: &str| {
            synthetic_view(
                &cell,
                arm,
                100.0,
                Metric::Measured(1000),
                InvalidationState::Valid,
            )
        };
        let mut descriptive = view("foxhound");
        descriptive.settings_profile = Some("descriptive/matched".into());
        let summary = compute_targets_summary(&[descriptive], &cell, &[], &[]);
        assert!(!summary.foxhound_pages_per_sec.is_measured());
        let mut different = view("spider");
        different.workload_digest.push_str("-other");
        let summary = compute_targets_summary(&[view("foxhound"), different], &cell, &[], &[]);
        assert!(!summary.spider_pages_per_sec.is_measured());
        assert!(!summary.foxhound_pages_per_sec.is_measured());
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
            ..TargetsCell::default()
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

        let summary = compute_targets_summary(&views, &cell, &[], &[]);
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
                spider_median_peak_sum_pss_bytes: Metric::Missing(
                    MissingReason::NoSamplesCollected {}
                ),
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
        let inv_summary = compute_targets_summary(&invalidated_views, &cell, &[], &[]);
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
            ..TargetsCell::default()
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
        let summary = compute_targets_summary(&views, &cell, &[], &[]);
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
                profile: RequestedRivalProfile {
                    rival: "fixture".to_owned(),
                    family: cell.family.clone(),
                    compile_axis: cell.compile_axis,
                    guarantee_axis: cell.guarantee_axis,
                    lifecycle: cell.lifecycle,
                },
                display_name: "Fixture".to_owned(),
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
                "spider_peak_memory_bytes": { "status": "measured", "data": 25 * mib },
                "spider_median_peak_sum_pss_bytes": { "status": "missing", "data": {"reason": "no_samples_collected"} }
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

    fn browser_work() -> (AdapterTrialSpec, AdapterTrialExecution, serde_json::Value) {
        let (mut spec, mut exec) = test_minimal_ok_spec_and_exec();
        spec.scenario = "browser".to_owned();
        spec.seed_url = "http://page-load.test:8080/plain".to_owned();
        spec.render_js = true;
        let rendered = rendered_warm_test_exec(1, 9101, "eng-1").output.unwrap();
        let output = exec.output.as_mut().expect("trial output");
        output.rendered_lifetime = rendered.rendered_lifetime;
        output.browser_launched = true;
        output.items.push(serde_json::from_value(serde_json::json!({
            "url": spec.seed_url, "status": 200, "format": "text",
            "main_text": "A page of many parts\nThis article loads its scripts, style sheets, images and fonts before its load event.\nIts text is the same on the page with ads and on the page without.\npage-load-ready-plain",
            "script_marker": "page-load-ready-plain", "rendered_page": rendered.items[0].rendered_page
        })).expect("page"));
        let mut requests = vec![test_observed_request(1, "page-load.test", "/plain", 200)];
        for (prefix, extension, count) in [
            ("style", "css", 40),
            ("script", "js", 40),
            ("image", "gif", 60),
            ("font", "woff2", 10),
        ] {
            for index in 1..=count {
                requests.push(test_observed_request(
                    requests.len() as u64 + 1,
                    "page-load.test",
                    &format!("/assets/{prefix}-{index}.{extension}"),
                    200,
                ));
            }
        }
        (spec, exec, serde_json::json!({"requests": requests}))
    }

    fn fixture_pod(
        manifest: &crate::competitor::ContainerScaffoldManifest,
    ) -> crate::container_pod::ContainerPodEvidence {
        use crate::container_pod::{
            ContainerPodEvidence, ContainerResourceSummary, CpuAccountingSource,
        };

        let mut per_container = BTreeMap::new();
        for service in &manifest.services {
            let summary = ContainerResourceSummary {
                name: service.name.clone(),
                role: service.role,
                executable: Some(service.executable.clone()),
                image_digest: Some(service.image_digest.clone()),
                peak_sum_pss_bytes: 1024,
                peak_sum_uss_bytes: 512,
                cpu_user_seconds: 0.01,
                cpu_system_seconds: 0.0,
                cpu_total_seconds: 0.01,
                processes_observed: 1,
                cpu_source: CpuAccountingSource::DedicatedCgroupV2,
            };
            per_container.insert(service.name.clone(), summary);
        }
        let processes = u32::try_from(per_container.len()).unwrap();
        ContainerPodEvidence {
            deployment_shape: manifest.deployment_shape.clone(),
            pod_name: "fixture".into(),
            executable: manifest.executable.clone(),
            image_digest: manifest.image_digest.clone(),
            effective_options: manifest.effective_options.clone(),
            unavailable_hosted_features: manifest.unavailable_hosted_features.clone(),
            accounted_containers: per_container.keys().cloned().collect(),
            omitted_children: Vec::new(),
            missing_required_services: Vec::new(),
            per_container,
            total_peak_sum_pss_bytes: u64::from(processes) * 1024,
            total_ram_gb_seconds: 0.01,
            total_cpu_user_seconds: f64::from(processes) * 0.01,
            total_cpu_system_seconds: 0.0,
            total_cpu_total_seconds: f64::from(processes) * 0.01,
            total_processes_observed: processes,
            memory_samples: 2,
            surviving_containers: 0,
        }
    }

    fn browser_warmup(
        arm: &str,
        spec: &AdapterTrialSpec,
        mut exec: AdapterTrialExecution,
        observations: &serde_json::Value,
        descriptive: bool,
    ) -> bool {
        let comp = fixture_competitor(arm, &mut exec);
        workload::verified_warmup(
            &comp,
            arm,
            spec,
            &exec,
            &TrialEvidence {
                observations: Some(observations),
                ..TrialEvidence::default()
            },
            descriptive,
        )
    }

    fn browser_record(
        arm: &str,
        spec: &AdapterTrialSpec,
        exec: AdapterTrialExecution,
        observations: &serde_json::Value,
    ) -> Layer3TrialRecord {
        captured_record(arm, spec, exec, observations, None)
    }

    fn fixture_competitor(arm: &str, exec: &mut AdapterTrialExecution) -> LoadedCompetitor {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join(arm), &ws).unwrap();
        if let Some(manifest) = &comp.manifest.container {
            exec.output.as_mut().unwrap().container_pod = Some(fixture_pod(manifest));
        }
        comp
    }

    fn captured_record(
        arm: &str,
        spec: &AdapterTrialSpec,
        mut exec: AdapterTrialExecution,
        observations: &serde_json::Value,
        answers: Option<&goodfetch_test_support::ArticleAnswers>,
    ) -> Layer3TrialRecord {
        let ws = default_workspace_root();
        let comp = fixture_competitor(arm, &mut exec);
        let mut req = test_compare_request(ws, arm, &spec.scenario, spec.expected_pages, 91);
        req.lifecycle = exec.lifecycle;
        build_trial_record(
            &req,
            "abc",
            &crate::identity::tests::sample_identity(),
            &comp,
            arm,
            &spec.scenario,
            spec.compile_axis,
            spec.guarantee_axis,
            0,
            "job",
            spec,
            &exec,
            Some(observations),
            answers,
            &InvalidationState::Valid,
        )
    }

    #[rstest::rstest]
    #[case::no_browser(|life: &mut RenderedLifetimeEvidence| life.browser_processes.clear(), false, 0)]
    #[case::no_ticks(|life: &mut RenderedLifetimeEvidence| life.browser_processes[0].start_time_ticks = None, false, 0)]
    #[case::no_boot(|life: &mut RenderedLifetimeEvidence| life.driver_process.boot_id = None, false, 0)]
    #[case::no_engine(|life: &mut RenderedLifetimeEvidence| life.engine_process = None, false, 0)]
    #[case::no_instance(|life: &mut RenderedLifetimeEvidence| life.engine_instance_id.clear(), false, 0)]
    #[case::cold_reuse(|life: &mut RenderedLifetimeEvidence| life.browser_lifetime = crate::types::BrowserLifetimeScope::ReusedAcrossJobs, true, 1)]
    fn browser_false_success_requires_a_contradiction(
        #[case] change: fn(&mut RenderedLifetimeEvidence),
        #[case] eligible: bool,
        #[case] false_successes: u64,
    ) {
        let (spec, mut exec, obs) = browser_work();
        exec.lifecycle = LifecycleKind::Cold;
        let output = exec.output.as_mut().unwrap();
        change(output.rendered_lifetime.as_mut().unwrap());

        let mut row = browser_record("playwright", &spec, exec, &obs);
        assert!(invalidate_mislabeled_lifecycle_records(
            std::slice::from_mut(&mut row)
        ));
        assert!(!row.oracle_ok && !row.same_work_ok);
        assert_eq!(row.verified_results, 0);
        assert_eq!(row.false_success_count, false_successes);
        assert_eq!(row.witness_eligibility.is_eligible(), eligible);
    }

    fn overstate_deliveries(exec: &mut AdapterTrialExecution) {
        let reply = exec.output.as_mut().expect("two delivered items");
        reply.pages_fetched = 3;
        reply.delivery_timing = Some(crate::types::DeliveryTiming::from_milestones(
            Some(20.0),
            Some(80.0),
            100.0,
            3,
        ));
    }

    fn assert_contradicted_job(row: &Layer3TrialRecord) {
        assert!(row.witness_eligibility.is_eligible());
        assert!(!row.oracle_ok && !row.same_work_ok);
        assert!(row.failed_reason.is_some());
        assert_eq!(row.false_success_count, 1);
        assert_eq!(row.verified_results, 0);
        let timing = row.delivery_timing.expect("retain the delivery window");
        assert_eq!(timing.first_result_ms, Some(20.0));
        assert_eq!(timing.last_consumed_ms, Some(80.0));
        assert_eq!(timing.steady_rate_per_sec, None);
    }

    fn handled_articles(answers: &goodfetch_test_support::ArticleAnswers) -> AdapterTrialExecution {
        handled_test_exec(handled_test_items(answers, false), Some(2))
    }

    fn extracted_articles(
        answers: &goodfetch_test_support::ArticleAnswers,
    ) -> AdapterTrialExecution {
        make_extraction_exec(full_body_items_from_answers(answers))
    }

    #[test]
    fn matched_native_job_needs_a_client_disclosure_even_with_complete_articles() {
        let (answers, obs) = sample_extraction_answers_and_obs();
        let spec = article_test_spec("extraction", true);
        let mut exec = extracted_articles(&answers);
        exec.output.as_mut().unwrap().http_client = None;
        let ws = default_workspace_root();
        let peer = load_competitor_dir(&default_registry_dir(&ws).join("crawlee-js"), &ws)
            .expect("pinned client");
        let smoke = crate::validate::evaluate_smoke_trial_with_answers(
            "crawlee-js",
            "extraction",
            &peer.manifest.scenarios["extraction"],
            &spec,
            &exec,
            &obs,
            Some(Ok(&answers)),
        );
        let row = captured_record("crawlee-js", &spec, exec, &obs, Some(&answers));
        assert!(row.oracle_ok && smoke.functional_smoke_ok);
        assert_eq!(row.false_success_count, 0);
        assert_eq!(row.verified_results, 0);
        assert!(!row.witness_eligibility.is_eligible());
        assert!(!smoke.passed && !smoke.comparison_ineligible.is_empty());
    }

    fn http_article_client() -> HttpClientEvidence {
        let mut client = HttpClientEvidence::fixture(1, 10_000);
        client.page_attempts = Some(2);
        client.budget_rejections = Some(0);
        client.settings.page_budget = Some(2);
        client
    }

    #[rstest::rstest]
    #[case::observed(|_: &mut HttpClientEvidence| {}, true, 2)]
    #[case::unknown_worker_limit(|c: &mut HttpClientEvidence| c.settings.worker_limit = None, false, 0)]
    #[case::unobserved_dispatches(|c: &mut HttpClientEvidence| {
        c.settings.page_budget = None;
        c.page_attempts = None;
        c.budget_rejections = None;
    }, true, 2)]
    #[case::parallelism(|c: &mut HttpClientEvidence| c.settings.worker_limit = Some(2), false, 0)]
    #[case::timeout(|c: &mut HttpClientEvidence| c.settings.request_timeout_ms = Some(9_000), false, 0)]
    #[case::retained_transport(|c: &mut HttpClientEvidence| {
        c.settings.client_scope = Some(crate::types::HttpScope::Process);
    }, false, 0)]
    #[case::no_client(|c: &mut HttpClientEvidence| {
        c.settings.client_scope = Some(crate::types::HttpScope::Disabled);
    }, false, 0)]
    #[case::fresh_per_request(|c: &mut HttpClientEvidence| {
        c.settings.client_scope = Some(crate::types::HttpScope::Request);
    }, true, 2)]
    #[case::insufficient_budget(|c: &mut HttpClientEvidence| c.settings.page_budget = Some(1), false, 0)]
    #[case::budget_exceeded(|c: &mut HttpClientEvidence| c.page_attempts = Some(3), false, 0)]
    #[case::too_few_dispatches(|c: &mut HttpClientEvidence| c.page_attempts = Some(1), false, 0)]
    #[case::retried_pages(|c: &mut HttpClientEvidence| {
        c.settings.page_budget = None;
        c.page_attempts = Some(3);
    }, false, 0)]
    #[case::automatic_retry(|c: &mut HttpClientEvidence| c.settings.retry_limit = Some(1), false, 0)]
    #[case::transport_retry(|c: &mut HttpClientEvidence| c.settings.transport_retry_limit = Some(1), false, 0)]
    #[case::robots_on(|c: &mut HttpClientEvidence| c.settings.policy_scope = Some(crate::types::HttpScope::Job), false, 0)]
    #[case::warm_documents(|c: &mut HttpClientEvidence| {
        c.settings.document_cache = Some(crate::types::DocumentCacheState::Warm);
    }, false, 0)]
    fn matched_http_controls_preserve_the_oracle_and_constrain_credit(
        #[case] change: fn(&mut HttpClientEvidence),
        #[case] eligible: bool,
        #[case] credit: u64,
    ) {
        let (answers, obs) = sample_extraction_answers_and_obs();
        let spec = article_test_spec("extraction", true);
        let mut exec = extracted_articles(&answers);
        let mut client = http_article_client();
        change(&mut client);
        exec.output.as_mut().unwrap().http_client = Some(Box::new(client));
        let ws = default_workspace_root();
        let peer = load_competitor_dir(&default_registry_dir(&ws).join("crawlee-js"), &ws)
            .expect("pinned client");
        let smoke = crate::validate::evaluate_smoke_trial_with_answers(
            "crawlee-js",
            "extraction",
            &peer.manifest.scenarios["extraction"],
            &spec,
            &exec,
            &obs,
            Some(Ok(&answers)),
        );
        let row = captured_record("crawlee-js", &spec, exec, &obs, Some(&answers));
        assert!(row.oracle_ok && smoke.oracle_ok);
        assert_eq!(row.false_success_count, 0);
        assert_eq!(row.witness_eligibility.is_eligible(), eligible);
        assert_eq!(row.same_work_ok, eligible);
        assert_eq!(row.verified_results, credit);
        assert_eq!(row.failed_reason.is_none(), eligible);
        assert_eq!(smoke.comparison_ineligible.is_empty(), eligible);
        assert_eq!(smoke.passed, eligible);
        assert_eq!(smoke.jobs[0].http_client.as_deref(), Some(&client));
    }

    #[rstest::rstest]
    #[case::handled("handled", false, handled_articles)]
    #[case::extraction("extraction", true, extracted_articles)]
    fn overreported_articles_preserve_the_cost_without_full_credit(
        #[case] scenario: &str,
        #[case] extract: bool,
        #[case] run: fn(&goodfetch_test_support::ArticleAnswers) -> AdapterTrialExecution,
    ) {
        let (answers, obs) = sample_extraction_answers_and_obs();
        let spec = article_test_spec(scenario, extract);
        let mut exec = run(&answers);
        overstate_deliveries(&mut exec);
        let row = captured_record("foxhound", &spec, exec, &obs, Some(&answers));
        assert_contradicted_job(&row);
    }

    fn rendered_work() -> (AdapterTrialSpec, AdapterTrialExecution, serde_json::Value) {
        let (mut spec, _, _) = browser_work();
        spec.scenario = "rendered".into();
        spec.seed_url = "http://rendered.localhost:8080/sites/2/1".into();
        spec.expected_pages = 2;
        let exec = rendered_warm_test_exec(2, 9101, "eng-1");
        let obs = serde_json::json!({
            "requests": [
                test_observed_request(1, "rendered.localhost", "/sites/2/1", 200),
                test_observed_request(2, "rendered.localhost", "/sites/2/2", 200)
            ],
            "unrecorded_requests": 0
        });
        (spec, exec, obs)
    }

    #[test]
    fn leaked_containers_remove_the_verified_delivery_rate() {
        let (answers, obs) = sample_extraction_answers_and_obs();
        let spec = article_test_spec("extraction", true);
        let mut exec = extracted_articles(&answers);
        exec.output.as_mut().unwrap().delivery_timing = Some(
            crate::types::DeliveryTiming::from_milestones(Some(20.0), Some(80.0), 100.0, 2),
        );
        let mut row = captured_record("firecrawl-local", &spec, exec, &obs, Some(&answers));
        assert_eq!(row.verified_results, 2);
        propagate_surviving_containers_to_records(
            std::slice::from_mut(&mut row),
            "firecrawl-local",
            LifecycleKind::Cold,
            1,
            "container cleanup",
        );
        assert_eq!(row.surviving_children, 1);
        assert_eq!(row.verified_results, 0);
        assert_eq!(row.delivery_timing.unwrap().steady_rate_per_sec, None);
    }

    #[test]
    fn overreported_rendered_job_preserves_the_cost_without_full_credit() {
        let (spec, mut exec, obs) = rendered_work();
        overstate_deliveries(&mut exec);
        let row = browser_record("playwright", &spec, exec, &obs);
        assert_contradicted_job(&row);
    }

    fn alternative_browser_work(
        arm: &str,
        scenario: &str,
    ) -> (AdapterTrialSpec, AdapterTrialExecution, serde_json::Value) {
        use crate::types::{SandboxCondition, ViewportSize};

        let (spec, mut exec, obs) = if scenario == "rendered" {
            rendered_work()
        } else {
            browser_work()
        };
        let output = exec.output.as_mut().expect("trial output");
        let life = output.rendered_lifetime.as_mut().expect("lifetime");
        life.chrome_version = None;
        if arm == "firecrawl" {
            life.session_reuse = crate::types::SessionReuseScope::FreshPerJob;
        }
        life.sandbox = match arm {
            "lightpanda" => SandboxCondition::Incompatible {
                reason: "Lightpanda has no Chromium renderer sandbox".into(),
            },
            "camoufox" => SandboxCondition::Unknown,
            "firecrawl" => SandboxCondition::Disabled,
            _ => unreachable!(
                "invariant: each alternative browser case names a known arm, got {arm}"
            ),
        };
        for item in &mut output.items {
            let page = item.rendered_page.as_mut().expect("page evidence");
            page.sandbox = Some(life.sandbox.clone());
            page.browser_pid = Some(9201);
            if arm == "firecrawl" {
                if item.url != spec.seed_url {
                    page.public_context_marker = Some("isolated".into());
                }
                page.viewport = Some(ViewportSize {
                    width: 1280,
                    height: 800,
                });
            }
        }
        (spec, exec, obs)
    }

    #[rstest::rstest]
    #[case::camoufox_browser("camoufox", "browser", 1, 10.0)]
    #[case::camoufox_rendered("camoufox", "rendered", 2, 5.0)]
    #[case::lightpanda_browser("lightpanda", "browser", 1, 10.0)]
    #[case::lightpanda_rendered("lightpanda", "rendered", 2, 5.0)]
    #[case::service("firecrawl", "rendered", 2, 5.0)]
    fn descriptive_browser_delivery_is_separate_from_comparison_credit(
        #[case] arm: &str,
        #[case] scenario: &str,
        #[case] delivered: u64,
        #[case] rate: f64,
    ) {
        let (spec, exec, obs) = alternative_browser_work(arm, scenario);
        let mut row = browser_record(arm, &spec, exec, &obs);
        row.key.settings_profile = Some("descriptive/matched".into());
        assert!(row.oracle_ok && !row.same_work_ok);
        assert!(!row.witness_eligibility.is_eligible());
        assert!(!row.is_verified_delivery());
        assert_eq!((row.verified_results, row.false_success_count), (0, 0));

        let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();

        let view = &views[0];
        assert_eq!((view.blocks_completed, view.blocks_total), (0, 1));
        assert_eq!(view.view1_raw.verified_results, 0);
        assert!(view.view2_per_verified.wall_ms_per_verified.is_none());
        assert_eq!(
            serde_json::to_value(view).unwrap()["descriptive_delivery"],
            serde_json::json!({
                "blocks_completed": 1,
                "completion_rate": 1.0,
                "delivered_results": delivered,
                "delivered_per_sec": rate,
            })
        );
    }

    #[rstest::rstest]
    #[case::browser("browser", 1)]
    #[case::rendered("rendered", 2)]
    fn invalid_descriptive_browser_cell_keeps_counts_without_delivery_rates(
        #[case] scenario: &str,
        #[case] delivered: u64,
    ) {
        let (spec, exec, obs) = alternative_browser_work("camoufox", scenario);
        let mut first = browser_record("camoufox", &spec, exec, &obs);
        first.key.settings_profile = Some("descriptive/matched".into());
        let mut second = first.clone();
        second.key.block = first.key.block + 1;
        second.key.attempt_id = "incomplete-preparation".into();
        let job = second
            .provenance
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap();
        job.verified_warmups = job.inputs.warmup_iterations + 1;

        let views = build_views(&[first, second], &ComputeRateCard::default_public()).unwrap();

        let view = &views[0];
        assert!(!view.invalidation.is_valid());
        let wire = serde_json::to_value(view).unwrap();
        let observations = &wire["descriptive_delivery"];
        assert_eq!(observations["blocks_completed"], 1);
        assert_eq!(observations["delivered_results"], delivered);
        assert!(observations["completion_rate"].is_null());
        assert!(observations["delivered_per_sec"].is_null());
        assert!(wire["completion_rate"].is_null());
        assert!(wire["view1_raw"]["throughput_verified_per_sec"].is_null());
        assert_eq!(wire["feasibility"], "unavailable");
    }

    #[rstest::rstest]
    #[case::missing_site(|job: &mut Layer3TrialRecord| {
        let proof = job.provenance.as_mut().unwrap();
        proof.workload.as_mut().unwrap().traffic = None;
    })]
    #[case::missing_process(|job: &mut Layer3TrialRecord| {
        job.rendered_lifetime.as_mut().unwrap().browser_processes.clear();
    })]
    #[case::contradicted_engine(|job: &mut Layer3TrialRecord| {
        let life = job.rendered_lifetime.as_mut().unwrap();
        life.chrome_version = Some("159.0.8154.6".into());
    })]
    #[case::wrong_profile(|job: &mut Layer3TrialRecord| {
        job.product = "playwright".into();
        job.key.arm = "playwright".into();
    })]
    #[case::inflated_count(|job: &mut Layer3TrialRecord| job.key.workload_size = Some(2))]
    #[case::timeout(|job: &mut Layer3TrialRecord| job.timed_out = true)]
    #[case::survivor(|job: &mut Layer3TrialRecord| job.surviving_children = 1)]
    #[case::ordinary_failure(|job: &mut Layer3TrialRecord| job.failed_reason = Some("aborted".into()))]
    fn descriptive_delivery_requires_the_original_browser_proof(
        #[case] change: fn(&mut Layer3TrialRecord),
    ) {
        let (spec, exec, obs) = alternative_browser_work("camoufox", "browser");
        let mut row = browser_record("camoufox", &spec, exec, &obs);
        row.key.settings_profile = Some("descriptive/matched".into());
        change(&mut row);

        let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();

        let observation = views[0].descriptive_delivery.as_ref().unwrap();
        assert_eq!(observation.blocks_completed, 0);
        assert_eq!(observation.delivered_results, 0);
    }

    #[test]
    fn service_profile_does_not_cover_an_unrecognized_browser_sandbox() {
        let (spec, exec, obs) = alternative_browser_work("firecrawl", "rendered");
        let mut row = browser_record("firecrawl", &spec, exec, &obs);
        row.key.settings_profile = Some("descriptive/matched".into());
        let sandbox = crate::types::SandboxCondition::Incompatible {
            reason: "unsupported sandbox".into(),
        };
        row.rendered_lifetime.as_mut().unwrap().sandbox = sandbox.clone();
        row.provenance.as_mut().unwrap().observed_browser_sandbox = Some(sandbox);

        let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();

        let observation = views[0].descriptive_delivery.as_ref().unwrap();
        assert_eq!(observation.delivered_results, 0);
    }

    #[test]
    fn missing_lightpanda_resources_count_against_descriptive_completion_and_rate() {
        let (spec, mut exec, mut obs) = alternative_browser_work("lightpanda", "browser");
        let mut first = browser_record("lightpanda", &spec, exec.clone(), &obs);
        first.key.settings_profile = Some("descriptive/matched".into());
        let life = exec
            .output
            .as_mut()
            .unwrap()
            .rendered_lifetime
            .as_mut()
            .unwrap();
        life.browser_lifetime = crate::types::BrowserLifetimeScope::ReusedAcrossJobs;
        obs["requests"].as_array_mut().unwrap().truncate(41);
        let mut second = browser_record("lightpanda", &spec, exec, &obs);
        second.key.settings_profile = Some("descriptive/matched".into());
        second.key.block = 1;
        second.key.attempt_id = "second".into();
        let mut rows = [first, second];
        assert!(!invalidate_mislabeled_lifecycle_records(&mut rows));

        let views = build_views(&rows, &ComputeRateCard::default_public()).unwrap();

        let view = &views[0];
        let observation = view.descriptive_delivery.as_ref().unwrap();
        assert_eq!((view.blocks_total, observation.blocks_completed), (2, 1));
        assert_eq!(view.view1_raw.false_success_count, 1);
        assert_eq!(observation.delivered_results, 1);
        assert!((observation.completion_rate.expect("valid cell") - 0.5).abs() < 1e-12);
        assert!((observation.delivered_per_sec.expect("valid cell") - 5.0).abs() < 1e-12);
    }

    #[rstest::rstest]
    #[case::observed(|_: &mut AdapterTrialExecution| {}, true)]
    #[case::no_pod(|e: &mut AdapterTrialExecution| e.output.as_mut().unwrap().container_pod = None, false)]
    #[case::omission(|e: &mut AdapterTrialExecution| {
        let pod = e.output.as_mut().unwrap().container_pod.as_mut().unwrap();
        pod.missing_required_services.push("api".into());
    }, false)]
    #[case::different_image(|e: &mut AdapterTrialExecution| {
        let pod = e.output.as_mut().unwrap().container_pod.as_mut().unwrap();
        pod.image_digest.clear();
    }, false)]
    #[case::live_container(|e: &mut AdapterTrialExecution| {
        let pod = e.output.as_mut().unwrap().container_pod.as_mut().unwrap();
        pod.surviving_containers = 1;
    }, false)]
    #[case::live_child(|e: &mut AdapterTrialExecution| e.surviving_children = 1, false)]
    fn discarded_service_job_requires_the_declared_deployment(
        #[case] change: fn(&mut AdapterTrialExecution),
        #[case] verified: bool,
    ) {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join("firecrawl"), &ws)
            .expect("pinned deployment");
        let (spec, mut exec, observations) = alternative_browser_work("firecrawl", "rendered");
        exec.output.as_mut().unwrap().container_pod =
            Some(fixture_pod(comp.manifest.container.as_ref().unwrap()));
        change(&mut exec);
        let evidence = TrialEvidence {
            observations: Some(&observations),
            ..TrialEvidence::default()
        };
        assert_eq!(
            workload::verified_warmup(&comp, "firecrawl", &spec, &exec, &evidence, true),
            verified
        );
    }

    #[rstest::rstest]
    #[case("lightpanda", "browser")]
    #[case("camoufox", "browser")]
    #[case("lightpanda", "rendered")]
    #[case("camoufox", "rendered")]
    #[case("firecrawl", "rendered")]
    fn alternative_browser_profile_preserves_delivery_evidence(
        #[case] arm: &str,
        #[case] scenario: &str,
    ) {
        let (spec, mut exec, obs) = alternative_browser_work(arm, scenario);
        let evaluate =
            |exec: &AdapterTrialExecution| captured_record(arm, &spec, exec.clone(), &obs, None);
        let clean = evaluate(&exec);
        assert!(clean.oracle_ok, "{:?}", clean.failed_reason);
        assert!(!clean.same_work_ok);
        assert!(!clean.witness_eligibility.is_eligible());
        assert_eq!((clean.verified_results, clean.false_success_count), (0, 0));
        assert!(!browser_warmup(arm, &spec, exec.clone(), &obs, false));
        assert!(browser_warmup(arm, &spec, exec.clone(), &obs, true));
        exec.output
            .as_mut()
            .expect("output")
            .items
            .last_mut()
            .expect("page")
            .script_marker = None;
        let broken = evaluate(&exec);
        assert!(!broken.oracle_ok);
        assert!(!browser_warmup(arm, &spec, exec.clone(), &obs, true));
        assert!(broken.witness_eligibility.is_eligible());
        assert_eq!(broken.false_success_count, 1, "{:?}", broken.failed_reason);
    }

    #[rstest::rstest]
    #[case::lightpanda_browser(
        "lightpanda",
        "browser",
        crate::types::SessionReuseScope::SharedWithinJob
    )]
    #[case::camoufox_browser(
        "camoufox",
        "browser",
        crate::types::SessionReuseScope::SharedWithinJob
    )]
    #[case::lightpanda_rendered(
        "lightpanda",
        "rendered",
        crate::types::SessionReuseScope::SharedWithinJob
    )]
    #[case::camoufox_rendered(
        "camoufox",
        "rendered",
        crate::types::SessionReuseScope::SharedWithinJob
    )]
    #[case::isolated_service("firecrawl", "rendered", crate::types::SessionReuseScope::FreshPerJob)]
    fn alternative_browser_smoke_distinguishes_comparison_requirements(
        #[case] arm: &str,
        #[case] scenario: &str,
        #[case] session: crate::types::SessionReuseScope,
    ) {
        let (spec, mut exec, obs) = alternative_browser_work(arm, scenario);
        let ws = default_workspace_root();
        let competitor = load_competitor_dir(&default_registry_dir(&ws).join(arm), &ws)
            .expect("pinned browser manifest");
        let validate = |exec: &AdapterTrialExecution| {
            crate::validate::evaluate_smoke_trial_with_answers(
                arm,
                scenario,
                &competitor.manifest.scenarios[scenario],
                &spec,
                exec,
                &obs,
                None,
            )
        };
        let clean = validate(&exec);
        assert!(clean.functional_smoke_ok, "{:?}", clean.violations);
        assert!(clean.same_work_ok && clean.oracle_ok);
        assert!(!clean.passed && !clean.guarantees_ok);
        assert_eq!(clean.comparison_ineligible.len(), 1);
        let life = clean.jobs[0].rendered_lifetime.as_ref().expect("lifetime");
        assert_eq!(life.session_reuse, session);
        exec.output.as_mut().expect("output").items[0].status = 500;
        let broken = validate(&exec);
        assert!(!broken.functional_smoke_ok);
        assert_eq!(broken.comparison_ineligible, Vec::<String>::new());
    }

    #[rstest::rstest]
    #[case("lightpanda", "browser", "sandbox")]
    #[case("camoufox", "browser", "version")]
    #[case("lightpanda", "rendered", "pid")]
    #[case("camoufox", "rendered", "sandbox")]
    #[case("firecrawl", "rendered", "viewport")]
    #[case("firecrawl", "rendered", "missing")]
    fn alternative_browser_profiles_never_hide_contradictory_evidence(
        #[case] arm: &str,
        #[case] scenario: &str,
        #[case] mismatch: &str,
    ) {
        let (spec, mut exec, obs) = alternative_browser_work(arm, scenario);
        let output = exec.output.as_mut().expect("output");
        let page = output.items[0]
            .rendered_page
            .as_mut()
            .expect("page evidence");
        match mismatch {
            "sandbox" => page.sandbox = Some(crate::types::SandboxCondition::Full),
            "version" => {
                output
                    .rendered_lifetime
                    .as_mut()
                    .expect("lifetime")
                    .chrome_version = Some("159.0.8154.6".into());
            }
            "pid" => page.browser_pid = Some(9999),
            "viewport" => page.viewport.as_mut().expect("viewport").height = 99,
            "missing" => page.viewport = None,
            _ => {
                unreachable!("invariant: each case names a browser evidence field, got {mismatch}")
            }
        }
        let broken = browser_record(arm, &spec, exec, &obs);
        assert!(!broken.oracle_ok);
        assert!(broken.witness_eligibility.is_eligible());
        assert_eq!(broken.false_success_count, 1, "{:?}", broken.failed_reason);
    }

    #[test]
    fn alternative_browser_must_still_fetch_all_resources() {
        let (spec, exec, mut obs) = alternative_browser_work("lightpanda", "browser");
        obs["requests"]
            .as_array_mut()
            .expect("requests")
            .truncate(41);
        let ws = default_workspace_root();
        let competitor = load_competitor_dir(&default_registry_dir(&ws).join("lightpanda"), &ws)
            .expect("pinned browser manifest");
        let report = crate::validate::evaluate_smoke_trial_with_answers(
            "lightpanda",
            "browser",
            &competitor.manifest.scenarios["browser"],
            &spec,
            &exec,
            &obs,
            None,
        );
        assert_eq!((report.adapter_pages, report.observed_pages), (1, 1));
        assert!(!report.same_work_ok && !report.oracle_ok);
        assert!(!report.functional_smoke_ok && !report.passed);
        assert_eq!(report.comparison_ineligible, Vec::<String>::new());
        let traffic = report.jobs[0].traffic.as_ref().expect("site observations");
        assert_eq!(traffic.case_requests, 41);
        let result = browser_record("lightpanda", &spec, exec, &obs);
        assert_eq!(
            (result.verified_results, result.false_success_count),
            (0, 1)
        );
        assert!(result.witness_eligibility.is_eligible());
    }

    #[rstest::rstest]
    #[case("browser")]
    #[case("rendered")]
    fn ordinary_chromium_cannot_claim_a_diagnostic_sandbox(#[case] scenario: &str) {
        let (mut spec, exec, obs) = alternative_browser_work("camoufox", scenario);
        let evaluate =
            |spec: &AdapterTrialSpec| captured_record("playwright", spec, exec.clone(), &obs, None);
        let strict = evaluate(&spec);
        assert!(!strict.oracle_ok && !strict.same_work_ok);
        assert!(strict.witness_eligibility.is_eligible());
        assert_eq!(strict.false_success_count, spec.expected_pages);
        spec.extra
            .insert("require_sandbox".into(), serde_json::json!(false));
        let explicit = evaluate(&spec);
        assert!(explicit.oracle_ok && explicit.same_work_ok);
        assert_eq!(explicit.verified_results, spec.expected_pages);
    }

    #[rstest::rstest]
    #[case::missing("missing", false)]
    #[case::unobserved("unobserved", false)]
    #[case::requested_version("version", false)]
    #[case::viewport("viewport", false)]
    #[case::sandbox("sandbox", false)]
    #[case::account("account", false)]
    #[case::correct("ok", true)]
    fn page_load_requires_observed_browser_identity_and_settings(
        #[case] condition: &str,
        #[case] pass: bool,
    ) {
        let (mut spec, mut exec, obs) = browser_work();
        spec.extra.insert(
            crate::chrome::EXPECTED_CHROME_VERSION_SPEC_KEY.into(),
            serde_json::json!("Google Chrome for Testing 159.0.8154.6"),
        );
        let output = exec.output.as_mut().expect("trial output");
        let life = output.rendered_lifetime.as_mut().expect("lifetime");
        let page = output.items[0]
            .rendered_page
            .as_mut()
            .expect("page evidence");
        match condition {
            "missing" => output.rendered_lifetime = None,
            "unobserved" => life.browser_processes.clear(),
            "version" => life.chrome_version = Some("159.0.1.1".into()),
            "viewport" => page.viewport.as_mut().expect("viewport").width += 1,
            "sandbox" => life.sandbox = crate::types::SandboxCondition::Disabled,
            "account" => page.account = None,
            _ => {}
        }
        let verdict = browser_record("collie", &spec, exec, &obs);
        assert_eq!(verdict.same_work_ok, pass, "{:?}", verdict.failed_reason);
        assert_eq!(verdict.verified_results, u64::from(pass));
    }

    #[rstest::rstest]
    #[case::driver_only("collie", true, false, false)]
    #[case::reused_engine("collie", false, false, true)]
    #[case::claimed_reuse("playwright", false, true, true)]
    #[case::fresh_browser("playwright", false, false, false)]
    fn page_load_lifetime_is_set_by_the_planned_arm(
        #[case] arm: &str,
        #[case] fresh_engine: bool,
        #[case] reused: bool,
        #[case] invalid: bool,
    ) {
        let ws = default_workspace_root();
        let comp =
            load_competitor_dir(&default_registry_dir(&ws).join(arm), &ws).expect("registry");
        let mut req = test_compare_request(ws, arm, "browser", 1, 123);
        req.lifecycle = LifecycleKind::Warm;
        let (spec, mut exec, obs) = browser_work();
        exec.lifecycle = LifecycleKind::Warm;
        let first = build_trial_record(
            &req,
            "abc",
            &test_host_identity(),
            &comp,
            arm,
            "browser",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "job1",
            &spec,
            &exec,
            Some(&obs),
            None,
            &InvalidationState::Valid,
        );
        assert!(first.same_work_ok);
        let mut second = first.clone();
        let lt = second.rendered_lifetime.as_mut().unwrap();
        if fresh_engine {
            lt.engine_instance_id = "next-engine".into();
            lt.engine_process.as_mut().unwrap().pid += 10;
        }
        if reused {
            lt.browser_lifetime = crate::types::BrowserLifetimeScope::ReusedAcrossJobs;
        } else {
            lt.browser_processes[0].pid += 42;
            lt.browser_instance_ids[0].push_str("-next");
        }
        let mut rows = vec![first, second];
        assert_eq!(invalidate_mislabeled_lifecycle_records(&mut rows), invalid);
        assert_eq!(rows[0].invalidation.is_valid(), !invalid);
        rows[0].rendered_lifetime = None;
        assert!(invalidate_mislabeled_lifecycle_records(&mut rows[..1]));
    }

    #[test]
    fn failed_navigation_without_a_browser_does_not_invalidate_its_peer_jobs() {
        let ws = default_workspace_root();
        let arm = "playwright";
        let comp = load_competitor_dir(&default_registry_dir(&ws).join(arm), &ws).unwrap();
        let req = test_compare_request(ws, arm, "browser", 1, 91);
        let (spec, mut exec, obs) = browser_work();
        let record = |exec: &AdapterTrialExecution| {
            build_trial_record(
                &req,
                "abc",
                &test_host_identity(),
                &comp,
                arm,
                "browser",
                CompileAxis::Base,
                GuaranteeAxis::Matched,
                0,
                "job",
                &spec,
                exec,
                Some(&obs),
                None,
                &InvalidationState::Valid,
            )
        };
        let success = record(&exec);
        assert!(success.is_verified_delivery());
        exec.output = None;
        exec.termination = RunTermination::TimedOut;
        let mut rows = vec![success, record(&exec)];
        rows[1]
            .provenance
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap()
            .traffic = None;
        assert!(!invalidate_mislabeled_lifecycle_records(&mut rows));
        assert!(rows[0].is_verified_delivery());
        assert!(rows[1].invalidation.is_valid());
        assert!(rows[1].timed_out && rows[1].is_failed_or_disqualified());
        rows[1]
            .provenance
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap()
            .adapter_reported_browser_launch = Some(true);
        assert!(invalidate_mislabeled_lifecycle_records(&mut rows));
    }

    #[rstest::rstest]
    #[case::complete(|_: &mut AdapterTrialOutput, _: &mut serde_json::Value| {}, 1, 0, true, true)]
    #[case::duplicate_asset(|_: &mut AdapterTrialOutput, obs: &mut serde_json::Value| {
        obs["requests"][2] = obs["requests"][1].clone();
    }, 0, 1, false, true)]
    #[case::missing_script(|o: &mut AdapterTrialOutput, _: &mut serde_json::Value| {
        o.items[0].script_marker = None;
    }, 0, 1, false, true)]
    #[case::incomplete_log(|_: &mut AdapterTrialOutput, obs: &mut serde_json::Value| {
        obs["unrecorded_requests"] = serde_json::json!(1);
    }, 0, 0, false, false)]
    fn browser_counts_only_the_requested_document_with_its_loaded_resources_and_dom_text(
        #[case] change: fn(&mut AdapterTrialOutput, &mut serde_json::Value),
        #[case] verified: u64,
        #[case] false_success: u64,
        #[case] same_work: bool,
        #[case] eligible: bool,
    ) {
        let (spec, mut exec, mut observations) = browser_work();
        change(exec.output.as_mut().expect("output"), &mut observations);
        let row = browser_record("collie", &spec, exec.clone(), &observations);
        assert_eq!(row.verified_results, verified, "{:?}", row.failed_reason);
        assert_eq!(row.false_success_count, false_success);
        assert_eq!(row.same_work_ok, same_work);
        assert_eq!(row.witness_eligibility.is_eligible(), eligible);
        assert_eq!(
            browser_warmup("collie", &spec, exec.clone(), &observations, false),
            same_work
        );
        assert_eq!(
            browser_warmup("collie", &spec, exec, &observations, true),
            same_work
        );
    }

    #[rstest::rstest]
    #[case::http(false, true, 1)]
    #[case::browser(true, false, 0)]
    fn static_comparison_rejects_a_browser_even_when_http_counts_match(
        #[case] browser_launched: bool,
        #[case] same_work: bool,
        #[case] verified: u64,
    ) {
        let (mut spec, mut exec) = test_minimal_ok_spec_and_exec();
        spec.seed_url = "http://realistic.localhost:8080/sites/1/1".to_owned();
        let output = exec.output.as_mut().expect("trial output");
        output.http_client = Some(Box::new(HttpClientEvidence::fixture(1, 10_000)));
        output.browser_launched = browser_launched;
        output.items.push(
            serde_json::from_value(serde_json::json!({
                "url": spec.seed_url, "status": 200
            }))
            .expect("page"),
        );
        let obs = serde_json::json!({"requests": [
            test_observed_request(1, "realistic.localhost", "/sites/1/1", 200)
        ]});
        let result = captured_record("foxhound", &spec, exec, &obs, None);
        assert_eq!(
            result.verified_results, verified,
            "{:?}",
            result.failed_reason
        );
        assert_eq!(result.same_work_ok, same_work);
    }

    #[test]
    fn auto_cannot_get_credit_for_a_single_pass_over_static_pages() {
        let (mut spec, mut exec) = test_minimal_ok_spec_and_exec();
        spec.scenario = "auto".to_owned();
        spec.seed_url = "http://realistic.localhost:8080/sites/1/1".to_owned();
        exec.output.as_mut().expect("output").browser_launched = true;
        let obs = serde_json::json!({"requests": [
            test_observed_request(1, "realistic.localhost", "/sites/1/1", 200)
        ]});
        let result = captured_record("foxhound", &spec, exec, &obs, None);
        assert_eq!(result.verified_results, 0);
        assert!(!result.same_work_ok);
    }

    fn make_extraction_exec(items: Vec<crate::adapter::AdapterItem>) -> AdapterTrialExecution {
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            launch_unix_micros: None,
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
                http_client: Some(Box::new(http_article_client())),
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

    #[rstest::rstest]
    #[case::duplicate(0)]
    #[case::substitution(1)]
    #[case::incomplete(2)]
    fn extraction_requires_an_independent_complete_site_log(#[case] fault: u8) {
        let (answers, mut obs) = sample_extraction_answers_and_obs();
        match fault {
            0 => obs["requests"]
                .as_array_mut()
                .expect("requests")
                .push(test_observed_request(
                    2,
                    "article.localhost",
                    "/sites/2/1",
                    200,
                )),
            1 => obs["requests"][1]["target"] = "/sites/2/99".into(),
            _ => obs["unrecorded_requests"] = 1.into(),
        }
        let mut items = full_body_items_from_answers(&answers);
        items[0].status = 0;
        let rec = build_extraction_test_record(items, Some(&answers), &obs, "bad-site-proof");
        assert!(!rec.oracle_ok);
        assert!(!rec.same_work_ok);
        assert!(rec.failed_reason.is_some());
        assert_eq!(rec.verified_results, 0);
        if fault == 2 {
            assert_eq!(rec.false_success_count, 0);
            assert!(!rec.witness_eligibility.is_eligible());
        }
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
            resolve_compare_scenarios(&[], 10),
            vec!["raw", "polite", "extraction", "browser"]
        );
        assert_eq!(
            resolve_compare_scenarios(&["raw".to_owned()], 10),
            vec!["raw".to_owned()]
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let registry = default_registry_dir(dir.path());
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
            pin_test_workspace(dir.path()),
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
        let registry = default_registry_dir(dir.path());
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
            pin_test_workspace(dir.path()),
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
        printf '{{\"type\":\"done\",\"id\":\"%s\",\"result\":{{\"ok\":true,\"pages_fetched\":1,\"http_client\":{},\"items\":[{{\"url\":\"%s\",\"status\":200,\"bytes\":0}}],\"browser_launched\":false,\"elapsed_ms\":1.0}}}}\\n' \"$id\" \"$seed\"\n\
      fi\n\
      ;;\n\
  esac\n\
done\n",
            log_file.display(),
            serde_json::to_string(&HttpClientEvidence::fixture(1, 10_000)).unwrap(),
        );
        std::fs::write(&script, body).expect("write warm script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");
        script
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case::before_ready(false, 2, 0, false)]
    #[case::during_warmup(true, 1, 0, false)]
    #[case::during_measurement(true, 0, 1, false)]
    #[case::json_only(true, 0, 1, true)]
    fn a_dead_warm_session_never_creates_synthetic_trials(
        #[case] ready: bool,
        #[case] warmups: u32,
        #[case] attempted: usize,
        #[case] json_only: bool,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        let body = if ready {
            r#"echo '{"type":"ready","protocol":1}'; read -r line; exit 22"#
        } else {
            "exit 22"
        };
        let script = write_warm_warmup_adapter_script(dir.path(), &dir.path().join("dead.log"));
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write crashing driver");
        write_mock_competitor(
            &registry,
            "dead-warm",
            &["warm"],
            &[script.to_string_lossy().into_owned()],
        );
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "dead-warm", "raw", 1, 4751);
        req.blocks = 3;
        req.warmup_iterations = warmups;
        req.lifecycle = LifecycleKind::Warm;
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = true;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("dead-warm.lock"));
        let out = dir.path().join(if json_only {
            "report.json"
        } else {
            "trials.ndjson"
        });
        if json_only {
            req.json_out = Some(out.clone());
        } else {
            req.ndjson_out = Some(out.clone());
        }
        let error = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("a broken session cannot support a comparison");
        assert!(matches!(error, MicroError::WorkerFailed { .. }), "{error}");
        assert!(!out.exists());
        let selection: CampaignSelection = serde_json::from_slice(
            &std::fs::read(out.with_extension("profiles.json")).expect("frozen before warmup"),
        )
        .unwrap();
        assert_eq!(
            selection.profiles.len(),
            selected_axis_pairs(req.include_base_default).len()
        );
        assert!(
            selection
                .profiles
                .iter()
                .all(|profile| profile.rival == "dead-warm")
        );
        let partial = out.with_extension("partial.ndjson");
        if attempted == 0 {
            assert!(!partial.exists());
        } else {
            let records = parse_ndjson(&std::fs::read_to_string(partial).expect("partial ledger"))
                .expect("valid NDJSON");
            assert_eq!(records.len(), attempted);
            assert!(records[0].failed_reason.is_some());
            assert!(!records[0].invalidation.is_valid());
        }
    }

    #[test]
    fn unavailable_lifecycle_is_reported_without_substitution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_mock_competitor(
            &registry,
            "cold-only",
            &["cold"],
            &[std::env::current_exe()
                .expect("current exe")
                .to_string_lossy()
                .into_owned()],
        );
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), "cold-only", "raw", 1, 4751);
        req.lifecycle = LifecycleKind::Warm;
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = true;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("cold-only.lock"));
        req.ndjson_out = Some(dir.path().join("trials.ndjson"));
        let report = run_competitive_campaign_with_backend(&req, &backend).expect("gap report");
        let selection: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("trials.profiles.json")).expect("pre-run selection"),
        )
        .unwrap();
        let selection = selection["profiles"].as_array().unwrap();
        assert_eq!(selection.len(), report.axes.len());
        assert!(
            selection
                .iter()
                .all(|profile| profile["rival"] == "cold-only"
                    && profile["family"] == "raw"
                    && profile["lifecycle"] == "warm")
        );
        assert_eq!(report.total_trial_records, 0);
        assert_eq!(report.unsupported_rivals.len(), report.axes.len());
        assert!(
            report
                .unsupported_rivals
                .iter()
                .all(|gap| gap.reason.contains("warm"))
        );
        assert!(!report.publishable);
        assert_eq!(backend.recorded_cores(), Vec::<Vec<u32>>::new());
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
            let work = rec.provenance.as_ref().unwrap().workload.as_ref().unwrap();
            assert_eq!(work.verified_warmups, 0);
            let proof = serde_json::to_value(&rec.provenance).unwrap();
            assert_eq!(proof["execution_class"], "dev-isolated");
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

    fn held_out_profdata_sha256() -> String {
        load_and_verify_pgo_manifest(&default_committed_pgo_dir())
            .expect("committed held-out profile")
            .profdata_sha256
    }

    #[cfg(unix)]
    fn write_stub_shipped_bin(
        dir: &Path,
        name: &str,
        commit_sha: &str,
        axis: CompileAxis,
        version: &str,
    ) -> PathBuf {
        let path = dir.join(name);
        let payload = serde_json::json!({
            "allocator": "mimalloc",
            "profile": "release",
            "pgo_corpus_sha256": (axis == CompileAxis::Peak).then(held_out_profdata_sha256),
            "symbol_ordering": axis == CompileAxis::Peak,
            "target_triple": "x86_64-unknown-linux-musl",
            "commit_sha": commit_sha,
            "tree_dirty": false,
        });
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) printf '%s\\n' '{version}' ;;\n  {BUILD_INFO_JSON_FLAG}) printf '%s\\n' '{}' ;;\n  *) exit 1 ;;\nesac\n",
            serde_json::to_string(&payload).expect("serialize build info")
        );
        write_stub_script(&path, &script);
        path
    }

    #[cfg(unix)]
    fn write_stub_script(path: &Path, script: &str) {
        // Write via a short-lived child shell so the multi-threaded test runner
        // never holds a writable fd to the executable inode across parallel forks (ETXTBSY).
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$2\" > \"$1\" && chmod 0755 \"$1\"",
                "--",
                &path.to_string_lossy(),
                script,
            ])
            .status()
            .expect("create stub executable");
        assert!(status.success(), "creating stub executable exited {status}");
    }

    #[cfg(unix)]
    #[test]
    fn verify_shipped_binary_canonicalizes_relative_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stub_bin = write_stub_shipped_bin(
            dir.path(),
            "stub-foxhound-base",
            "deadbeef",
            CompileAxis::Base,
            "goodfetch-foxhound 0.0.0",
        );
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
    #[rstest::rstest]
    #[case::base_extraction(&["extraction"], CompileAxis::Base)]
    #[case::peak_extraction(&["extraction"], CompileAxis::Peak)]
    #[case::base_mixed(&["raw", "browser"], CompileAxis::Base)]
    fn compare_fails_closed_when_shipped_bin_targets_both_foxhound_and_collie(
        #[case] scenarios: &[&str],
        #[case] axis: CompileAxis,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let bin = dir.path().join("candidate");
        write_stub_script(&bin, "#!/bin/sh\n: > \"$0.invoked\"\nexit 1\n");
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", 1, 4739);
        req.tier = CampaignTier::Core;
        req.competitors.clear();
        req.scenarios = scenarios.iter().map(|name| (*name).to_owned()).collect();
        req.allow_dev_slot = true;
        req.allow_invalidated_artifact = false;
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare-multi-product.lock"));
        match axis {
            CompileAxis::Base => req.base_bin = Some(bin),
            CompileAxis::Peak => req.peak_bin = Some(bin),
        }

        let error = run_competitive_campaign_with_backend(&req, &backend).unwrap_err();

        assert!(matches!(error, MicroError::InvalidArgument(_)), "{error:?}");
        assert!(!dir.path().join("candidate.invoked").try_exists().unwrap());
        assert_eq!(backend.probe_count(), 0);
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case::foxhound_serving_collie("collie", "browser", "goodfetch-foxhound 0.0.0")]
    #[case::collie_serving_foxhound("foxhound", "raw", "goodfetch-collie 0.0.0")]
    #[case::different_version("foxhound", "raw", "goodfetch-foxhound 0.1.0")]
    #[case::no_eligible_product("foxhound", "browser", "goodfetch-foxhound 0.0.0")]
    #[case::other_program("foxhound", "raw", "foxhound 0.0.0")]
    #[case::malformed_version("foxhound", "raw", "goodfetch-foxhound 0.0.0 extra")]
    fn compare_rejects_a_shipped_binary_outside_the_selected_product_and_version(
        #[case] product: &str,
        #[case] scenario: &str,
        #[case] reported: &str,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let mut req = test_compare_request(default_workspace_root(), product, scenario, 1, 42);
        req.registry_dir = Some(registry);
        req.lock_path = Some(dir.path().join("compare.lock"));
        req.allow_invalidated_artifact = false;
        req.base_bin = Some(write_stub_shipped_bin(
            dir.path(),
            product,
            "deadbeef",
            CompileAxis::Base,
            reported,
        ));

        let result = run_competitive_campaign_with_backend(&req, &backend);

        assert!(
            matches!(result, Err(MicroError::InvalidArgument(_))),
            "{result:?}"
        );
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case::different_product("goodfetch-collie 0.0.0")]
    #[case::different_version("goodfetch-foxhound 0.1.0")]
    fn shipped_axes_require_the_same_product_and_version(#[case] peak_version: &str) {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = write_stub_shipped_bin(
            dir.path(),
            "base",
            "deadbeef",
            CompileAxis::Base,
            "goodfetch-foxhound 0.0.0",
        );
        let peak = write_stub_shipped_bin(
            dir.path(),
            "peak",
            "deadbeef",
            CompileAxis::Peak,
            peak_version,
        );

        let result = verify_requested_shipped_binaries(Some(&base), Some(&peak), "deadbeef", false);

        assert!(
            matches!(result, Err(MicroError::InvalidArgument(_))),
            "{result:?}"
        );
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
        let stub_bin = write_stub_shipped_bin(
            dir.path(),
            "stub-foxhound-only",
            "deadbeef",
            CompileAxis::Base,
            "goodfetch-foxhound 0.0.0",
        );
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
        let stub_foxhound = write_stub_shipped_bin(
            dir.path(),
            "stub-foxhound-excl",
            "deadbeef",
            CompileAxis::Base,
            "goodfetch-foxhound 0.0.0",
        );
        let stub_collie = write_stub_shipped_bin(
            dir.path(),
            "stub-collie-excl",
            "deadbeef",
            CompileAxis::Base,
            "goodfetch-collie 0.0.0",
        );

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
        let stub_foxhound = write_stub_shipped_bin(
            dir.path(),
            "stub-foxhound-trim",
            "deadbeef",
            CompileAxis::Base,
            "goodfetch-foxhound 0.0.0",
        );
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
        use crate::witness::raw_visit::tests::aggregated_realistic_observations;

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
                launch_unix_micros: None,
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
                    http_client: Some(Box::new(HttpClientEvidence::fixture(4, 10_000))),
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
        let build_agg = |dup_42: bool| aggregated_realistic_observations(1_001, dup_42, 0, 0);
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
        let expected = crawlee_js.manifest.scenarios["rendered"]
            .not_supported_reason
            .clone()
            .expect("recorded reason");
        let selected = [foxhound, crawlee_js];
        let req = test_compare_request(ws, "foxhound", "rendered", 11, 100);
        let plan = fixture_campaign(&req, &selected, CompileAxis::Peak);
        let unsupported = &plan.unsupported_rivals;
        assert_eq!(plan.selection.profiles.len(), 2);
        assert_eq!(plan.manifest.claims, []);
        assert_eq!(unsupported.len(), 1);
        assert!(plan.selection.profiles.contains(&unsupported[0].profile));
        assert_eq!(unsupported[0].profile.rival, "crawlee-js");
        assert_eq!(unsupported[0].profile.family, "rendered");
        assert_eq!(unsupported[0].profile.lifecycle, LifecycleKind::Cold);
        assert_eq!(unsupported[0].reason, expected);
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
                    public_context_marker: Some("public-fixture".into()),
                    browser_pid: None,
                }),
                bytes: 512,
            })
            .collect();
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            launch_unix_micros: None,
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
                    browser_processes: vec![crate::types::ProcessStartIdentity {
                        pid: engine_pid + 100,
                        start_time_ticks: Some(u64::from(engine_pid) + 10),
                        boot_id: Some("boot-a".into()),
                    }],
                    browser_instance_ids: vec![format!("chrome-{engine_pid}")],
                    browser_lifetime: crate::types::BrowserLifetimeScope::FreshPerJob,
                    session_reuse: crate::types::SessionReuseScope::SharedWithinJob,
                    requested_page_cache: PageCacheMode::Unchanged,
                    applied_page_cache: PageCacheMode::Unchanged,
                    requested_browser_cache_verify: crate::types::BrowserCacheVerifyMode::Changed,
                    applied_browser_cache_verify: crate::types::BrowserCacheVerifyMode::Changed,
                    opening_metrics: crate::types::BrowserOpeningMetrics::default(),
                    identity_settings: None,
                    lending_isolation: crate::types::LendingIsolationEvidence::all_preserved(),
                    sandbox: crate::types::SandboxCondition::Full,
                    chrome_version: Some("159.0.8154.6".into()),
                }),
                container_pod: None,
                http_client: None,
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
        let foxhound_job = |pid, label| {
            let mut exec = rendered_warm_test_exec(5, pid, label);
            exec.output.as_mut().unwrap().delivery_timing = Some(
                crate::types::DeliveryTiming::from_milestones(Some(20.0), Some(80.0), 100.0, 5),
            );
            let life = exec
                .output
                .as_mut()
                .unwrap()
                .rendered_lifetime
                .as_mut()
                .unwrap();
            life.identity_settings = Some(
                crate::witness::rendered::build_rendered_identity_settings(
                    crate::types::RenderedIdentityProfile::SharedPublicIdentity,
                    spec.concurrency,
                    None,
                    crate::types::SessionRotationSettings::default(),
                    true,
                    "live",
                    crate::types::BrowserCacheVerifyMode::Changed,
                    true,
                )
                .unwrap(),
            );
            exec
        };
        let exec_a = foxhound_job(9101, "eng-1");
        let exec_b = foxhound_job(9102, "eng-2");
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
        assert!(
            records[0]
                .delivery_timing
                .unwrap()
                .steady_rate_per_sec
                .is_some()
        );
        assert!(invalidate_mislabeled_lifecycle_records(&mut records));
        assert_eq!(
            records[0].delivery_timing.unwrap().steady_rate_per_sec,
            None
        );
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

    fn test_host_with_shipped_binaries(
        product: Product,
        base_sha: u8,
        peak_sha: u8,
    ) -> HostIdentity {
        let make = |axis: CompileAxis, digest: u8| VerifiedShippedBinary {
            product,
            version: ProductVersion::parse("0.0.0").expect("Product version"),
            axis,
            path: PathBuf::from(format!(
                "/opt/goodfetch/{}-{}",
                product.executable_name(),
                axis.label()
            )),
            sha256: format!("sha256:{digest:064x}"),
            build_info: ShippedBinaryBuildInfo {
                target_triple: crate::types::SHIPPED_LINUX_MUSL_TARGET.to_owned(),
                profile: "release".to_owned(),
                allocator: "mimalloc".to_owned(),
                pgo_corpus_sha256: (axis == CompileAxis::Peak).then(held_out_profdata_sha256),
                symbol_ordering: axis == CompileAxis::Peak,
                commit_sha: "707f6eabbf".to_owned(),
                tree_dirty: false,
            },
        };
        let mut host = crate::identity::tests::sample_identity();
        host.page_cache_mode = PageCacheMode::Unchanged;
        ShippedBinariesMetadata {
            base: Some(make(CompileAxis::Base, base_sha)),
            peak: Some(make(CompileAxis::Peak, peak_sha)),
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
            launch_unix_micros: None,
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
                http_client: None,
            }),
            diagnostic: None,
        };
        (spec, exec)
    }

    fn raw_timeout_record(arm: &str, log: Option<&serde_json::Value>) -> Layer3TrialRecord {
        let ws = default_workspace_root();
        let comp = load_competitor_dir(&default_registry_dir(&ws).join(arm), &ws).unwrap();
        let (mut spec, mut exec) = test_minimal_ok_spec_and_exec();
        spec.seed_url = "http://realistic.localhost:8080/sites/1/1".to_owned();
        exec.lifecycle = LifecycleKind::Cold;
        exec.termination = RunTermination::TimedOut;
        exec.usage.wall_seconds = 10.0;
        exec.output = None;
        build_trial_record(
            &test_compare_request(ws, arm, "raw", 1, 42),
            "abc123",
            &test_host_identity(),
            &comp,
            arm,
            "raw",
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            0,
            "att-0",
            &spec,
            &exec,
            log,
            None,
            &InvalidationState::Valid,
        )
    }

    #[rstest::rstest]
    #[case::first_party("foxhound")]
    #[case::rival("spider")]
    fn witnessed_raw_timeout_keeps_a_failed_delivery_without_a_correctness_failure(
        #[case] arm: &str,
    ) {
        let log = serde_json::json!({"requests": [], "unrecorded_requests": 0});
        let row = raw_timeout_record(arm, Some(&log));

        assert!(row.witness_eligibility.is_eligible());
        assert!(row.timed_out && row.is_failed_or_disqualified());
        assert_eq!(row.window_ms, 10_000.0);
        assert_eq!((row.verified_results, row.false_success_count), (0, 0));
        assert!(!row.oracle_ok && !row.same_work_ok);
        assert!(!row.has_oracle_failure());
        assert!(!row.has_work_mismatch());
    }

    #[rstest::rstest]
    #[case::missing(None)]
    #[case::incomplete(Some(serde_json::json!({"requests": [], "unrecorded_requests": 1})))]
    fn raw_timeout_without_a_complete_site_log_is_unverifiable(
        #[case] log: Option<serde_json::Value>,
    ) {
        let row = raw_timeout_record("foxhound", log.as_ref());

        assert!(!row.witness_eligibility.is_eligible());
        assert!(row.has_oracle_failure() && row.has_work_mismatch());
        assert_eq!((row.verified_results, row.false_success_count), (0, 0));
    }

    #[rstest::rstest]
    #[case::warm(|row: &mut Layer3TrialRecord| row.lifecycle = LifecycleKind::Warm)]
    #[case::unmeasured(|row: &mut Layer3TrialRecord| row.window_ms = 0.0)]
    #[case::inconsistent_duration(|row: &mut Layer3TrialRecord| row.usage.wall_seconds = 1.0)]
    #[case::leak(|row: &mut Layer3TrialRecord| row.surviving_children = 1)]
    #[case::invalidated(|row: &mut Layer3TrialRecord| row.invalidation = InvalidationState::InvalidatedOracle {
        reason: "site log lost".into(),
    })]
    #[case::credited(|row: &mut Layer3TrialRecord| row.verified_results = 1)]
    #[case::contradicted(|row: &mut Layer3TrialRecord| row.false_success_count = 1)]
    #[case::reply(|row: &mut Layer3TrialRecord| {
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.adapter_reported_success = Some(true);
    })]
    #[case::client_disclosure(|row: &mut Layer3TrialRecord| {
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.http_client = Some(Box::new(http_article_client()));
    })]
    #[case::cache_disclosure(|row: &mut Layer3TrialRecord| {
        row.provenance.as_mut().unwrap().document_cache_state = Some(crate::types::DocumentCacheState::Bypassed);
    })]
    #[case::missing_traffic(|row: &mut Layer3TrialRecord| {
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.traffic = None;
    })]
    #[case::site_activity(|row: &mut Layer3TrialRecord| {
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.traffic.as_mut().unwrap().total_requests = 1;
    })]
    fn raw_timeout_requires_an_intact_unanswered_cold_attempt(
        #[case] alter: fn(&mut Layer3TrialRecord),
    ) {
        let log = serde_json::json!({"requests": []});
        let mut row = raw_timeout_record("foxhound", Some(&log));
        alter(&mut row);

        assert!(row.has_oracle_failure() && row.has_work_mismatch());
        assert!(!row.is_verified_delivery());
    }

    fn shipped_row(
        product: Product,
        arm: &str,
        scenario: &str,
        axis: CompileAxis,
        digests: (u8, u8),
    ) -> Layer3TrialRecord {
        let ws = default_workspace_root();
        let name = match product {
            Product::Foxhound => "foxhound",
            Product::Collie => "collie",
        };
        let comp = load_competitor_dir(&default_registry_dir(&ws).join(name), &ws).unwrap();
        let req = test_compare_request(ws, name, scenario, 1, 4749);
        let host = test_host_with_shipped_binaries(product, digests.0, digests.1);
        let (mut spec, mut exec) = test_minimal_ok_spec_and_exec();
        spec.scenario = scenario.into();
        spec.compile_axis = axis;
        exec.lifecycle = LifecycleKind::Cold;
        build_trial_record(
            &req,
            "707f6eabbf",
            &host,
            &comp,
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
        )
    }

    #[rstest::rstest]
    #[case::raw_base(
        Product::Foxhound,
        "foxhound",
        "raw",
        CompileAxis::Base,
        "no-browser-on-http",
        None
    )]
    #[case::raw_peak(
        Product::Foxhound,
        "foxhound",
        "raw",
        CompileAxis::Peak,
        "no-browser-on-http",
        None
    )]
    #[case::browser_base(
        Product::Collie,
        "collie",
        "browser",
        CompileAxis::Base,
        "executes-java-script",
        Some(crate::types::SandboxCondition::Full)
    )]
    #[case::browser_peak(
        Product::Collie,
        "collie",
        "browser",
        CompileAxis::Peak,
        "executes-java-script",
        Some(crate::types::SandboxCondition::Full)
    )]
    #[case::actions_base(
        Product::Collie,
        "collie-guard-off",
        "collie",
        CompileAxis::Base,
        "executes-java-script",
        None
    )]
    #[case::actions_peak(
        Product::Collie,
        "collie-guard-off",
        "collie",
        CompileAxis::Peak,
        "executes-java-script",
        None
    )]
    fn shipped_arms_declare_the_build_guarantee_and_sandbox(
        #[case] product: Product,
        #[case] arm: &str,
        #[case] scenario: &str,
        #[case] axis: CompileAxis,
        #[case] expected: &str,
        #[case] sandbox: Option<crate::types::SandboxCondition>,
    ) {
        let row = shipped_row(product, arm, scenario, axis, (1, 2));
        let provenance = row.provenance.unwrap();
        assert!(provenance.declared_shared_binary);
        assert_eq!(provenance.required_guarantees, [expected]);
        assert_eq!(provenance.declared_guarantees, [expected]);
        assert_eq!(provenance.expected_browser_sandbox, sandbox);
    }

    #[test]
    fn one_shipped_binary_can_serve_both_collie_arms_on_the_same_axis() {
        let rows = [CompileAxis::Base, CompileAxis::Peak]
            .into_iter()
            .flat_map(|axis| {
                let mut browser = shipped_row(Product::Collie, "collie", "browser", axis, (3, 4));
                browser
                    .provenance
                    .as_mut()
                    .unwrap()
                    .observed_browser_sandbox = Some(crate::types::SandboxCondition::Full);
                [
                    browser,
                    shipped_row(Product::Collie, "collie-guard-off", "collie", axis, (3, 4)),
                    shipped_row(Product::Foxhound, "foxhound", "raw", axis, (1, 2)),
                ]
            })
            .collect::<Vec<_>>();
        let audit = crate::views::audit_trials_provenance(&rows, ExecutionClass::StrictExclusive);
        assert!(audit.claim_eligible, "{:?}", audit.violations);
        assert_eq!(audit.violations, []);
    }

    #[test]
    fn sharing_a_shipped_binary_across_build_axes_blocks_a_claim() {
        let rows = [CompileAxis::Base, CompileAxis::Peak]
            .map(|axis| shipped_row(Product::Foxhound, "foxhound", "raw", axis, (5, 5)));
        let audit = crate::views::audit_trials_provenance(&rows, ExecutionClass::StrictExclusive);
        assert!(!audit.claim_eligible);
        assert!(
            audit.violations.iter().any(|v| {
                v.kind == crate::types::ProvenanceViolationKind::UndeclaredBinaryReuse
            })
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
        let registry = default_registry_dir(dir.path());
        let exe = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor(&registry, "mock-a", &["cold"], std::slice::from_ref(&exe));
        write_mock_competitor(&registry, "mock-b", &["cold"], &[exe]);

        let workspace = pin_test_workspace(dir.path());
        let make_req = |allow_invalidated: bool, lock_name: &str| {
            let mut req = test_compare_request(workspace.clone(), "mock-a", "raw", 1, 4743);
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
        // A quiet test host alone does not qualify a two-block smoke campaign.
        assert!(!ok_report.publishable);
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
        adapter_ok: bool,
        verdict: &crate::witness::antibot_w8::W8TrialVerdict,
    ) -> (u64, u64, bool, bool, Option<String>) {
        evaluate_trial_verification(
            crate::antibot_w8::W8_SCENARIO_NAME,
            adapter_ok,
            None,
            None,
            None,
            None,
            Some(verdict),
        )
    }

    #[test]
    fn evaluate_trial_verification_zeros_w8_verified_results_on_failure_and_preserves_reason() {
        use crate::antibot_w8::{AntibotW8TrialEvidence, default_dimensions_for_arm};
        use crate::types::WitnessEligibility;
        use crate::witness::antibot_w8::W8TrialVerdict;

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
            eval_w8_verdict(false, &crashed_verdict);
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
            eval_w8_verdict(true, &partial_verdict);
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
            eval_w8_verdict(false, &ineligible_verdict);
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
            launch_unix_micros: None,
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
                http_client: None,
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
                ledger::Attempt::fixture(0, attempt),
                &spec,
                exec,
                TrialEvidence {
                    observations: Some(&obs),
                    ..TrialEvidence::default()
                },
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
            ledger::Attempt::fixture(0, "firecrawl-local-b0"),
            &spec,
            &exec_missing_pod,
            TrialEvidence {
                observations: Some(&obs),
                ..TrialEvidence::default()
            },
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
    fn peak_default_uses_every_spider_allocator_if_its_own_base_default_is_missing() {
        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("registry");
        let variants =
            spider
                .manifest
                .resolve_cell_profiles(CompileAxis::Peak, GuaranteeAxis::Default, true);
        assert_eq!(
            variants
                .iter()
                .map(|p| p.allocator.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["system", "jemalloc", "mimalloc"])
        );
    }

    #[test]
    fn shipped_preflight_ignores_first_party_without_the_requested_lifecycle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = dir.path().join("registry");
        write_core_foxhound_collie_registry(&registry);
        let exe = std::env::current_exe()
            .expect("exe")
            .to_string_lossy()
            .into_owned();
        write_mock_competitor_with_scenarios(
            &registry,
            "foxhound",
            &["warm"],
            &[exe],
            "[scenarios.extraction]\nsupported = true\nguarantees = []",
        );
        let mut req =
            test_compare_request(default_workspace_root(), "foxhound", "extraction", 3, 5);
        req.competitors.clear();
        req.registry_dir = Some(registry);
        req.base_bin = Some(dir.path().join("cold-collie-must-be-probed"));
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("missing Collie binary");
        assert!(
            err.to_string().contains("cold-collie-must-be-probed"),
            "{err}"
        );
    }

    #[rstest::rstest]
    #[case::zero_jobs(0, 10, 4, 10_000)]
    #[case::zero_concurrency(1, 10, 0, 10_000)]
    #[case::zero_pages(1, 0, 4, 10_000)]
    #[case::unrepresentable_deadline(1, 10, 4, 999)]
    fn invalid_work_amounts_are_not_silently_substituted(
        #[case] blocks: u32,
        #[case] pages: u64,
        #[case] concurrency: u32,
        #[case] timeout_us: u64,
    ) {
        let mut req = test_compare_request(default_workspace_root(), "foxhound", "raw", pages, 5);
        req.blocks = blocks;
        req.concurrency = concurrency;
        req.trial_timeout = Duration::from_micros(timeout_us);
        let dir = tempfile::tempdir().unwrap();
        req.lock_path = Some(dir.path().join("host.lock"));
        req.ndjson_out = Some(dir.path().join("jobs.ndjson"));
        let backend = MockCompareBackend::new(vec![MockCompareBackend::quiet_probe()]);
        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("invalid amount of work");
        assert!(matches!(err, MicroError::InvalidArgument(_)));
        assert_eq!(backend.probe_count(), 0);
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn small_realistic_graph_is_not_an_alias_for_raw() {
        let names = ["raw".to_owned(), "realistic".to_owned()];
        assert_eq!(resolve_compare_scenarios(&names, 6), names);
        assert_eq!(resolve_compare_scenarios(&names, 7), ["raw"]);
    }

    #[test]
    fn aliases_cannot_multiply_hypotheses_or_resurrect_an_excluded_arm() {
        let ws = default_workspace_root();
        let dir = default_registry_dir(&ws);
        let names = |requested: &[String], excluded: &[String]| {
            registry::select(&ws, &dir, CampaignTier::Full, requested, excluded)
                .expect("valid names")
                .into_iter()
                .map(|c| c.manifest.name)
                .collect::<BTreeSet<_>>()
        };
        let alias = "puppeteer-stagehand".to_owned();
        let canonical = "puppeteer".to_owned();
        let default = names(&[], &[]);
        assert!(default.contains("stagehand") && default.contains(&canonical));
        assert!(!default.contains(&alias));
        assert_eq!(
            names(std::slice::from_ref(&alias), &[]),
            BTreeSet::from([canonical.clone()])
        );
        let selected = registry::select(
            &ws,
            &dir,
            CampaignTier::Full,
            &[alias.clone(), canonical.clone(), "stagehand".into()],
            &[],
        )
        .unwrap();
        let req = test_compare_request(ws.clone(), "puppeteer", "browser", 1, 100);
        let profiles = fixture_campaign(&req, &selected, CompileAxis::Peak)
            .selection
            .profiles;
        assert_eq!(profiles.len(), 2);
        assert_eq!(
            profiles
                .iter()
                .map(|p| p.rival.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["puppeteer", "stagehand"])
        );
        assert!(names(&[alias], &[canonical]).is_empty());
        assert_eq!(
            resolve_compare_scenarios(
                &[
                    "realistic".into(),
                    "raw".into(),
                    "raw".into(),
                    "browser".into()
                ],
                10
            ),
            ["raw", "browser"]
        );
    }

    #[test]
    fn w8_first_party_arms_and_stock_headful_chrome_resolve_and_cohort_declares_w8() {
        let ws = default_workspace_root();
        let all = discover_competitors(&default_registry_dir(&ws), &ws).expect("discover");

        // Explicit W8 first-party arms + stock-headful-chrome must resolve against real registry.
        let matched = registry::select(
            &ws,
            &default_registry_dir(&ws),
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
            launch_unix_micros: None,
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
                http_client: None,
            }),
            diagnostic: Some("timed out".to_owned()),
        };
        let results = evaluate_scenario_witnesses(
            "collie-stealth-engine",
            crate::antibot_w8::W8_SCENARIO_NAME,
            &spec,
            &exec,
            &TrialEvidence {
                w8_oracle_answers: Some(&answers),
                ..TrialEvidence::default()
            },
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
