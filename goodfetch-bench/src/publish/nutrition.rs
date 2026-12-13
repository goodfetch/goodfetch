//! Benchmark Nutrition Label, ACM reproducibility bundle, `Crawl4AI` attribution,
//! and Markdown rendering for the 4-Level Benchmark Mapping (ADR 0025,
//! Spec #4667, ticket #4674).
//!
//! Size: one concern — structured publication disclosure artifacts (Benchmark
//! Nutrition Label, ACM reproducibility bundle, conditional `Crawl4AI`
//! attribution) and their paired Markdown report sections.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::four_level::{AxisSymmetry, FourLevelBenchmarkView};
use super::pareto::{Level4ParetoScope, ParetoScoringPolicy};
use super::price_table::ComputePriceTable;
use super::{
    BestRivalConclusion, DependentConclusionStatus, HoldStatus, IsoDate, PublishedArmConfiguration,
    PublishedCellRow, PublishedTrialSummary, RedoDisclosure, ReleaseAssetEntry,
    format_completion_with_ci, format_feasibility_label, format_memory_metric_mib,
    format_size_label, sha256_prefixed,
};
use crate::calibration::{CalibrationConfig, MarginConvention};
use crate::compare::{ShippedBinariesMetadata, VerifiedShippedBinary};
use crate::identity::{HostIdentity, HostIdentityHard};
use crate::stats::ClaimsManifest;
use crate::trial_schema::Layer3TrialRecord;
use crate::types::{ExecutionClass, OptimizationFlag, PgoDisclosure};
use crate::views::{COMPLETION_FEASIBILITY_FLOOR, CostValue, FeasibilityStatus};

/// Schema version for `bench/results/<id>/nutrition-label.json`.
pub const NUTRITION_LABEL_SCHEMA_VERSION: &str = "goodfetch-bench.nutrition-label.v1";

/// Schema version for `bench/results/<id>/reproducibility-bundle.json`.
pub const ACM_REPRODUCIBILITY_BUNDLE_SCHEMA_VERSION: &str =
    "goodfetch-bench.acm-reproducibility-bundle.v1";

/// Canonical `Crawl4AI` upstream repository URL cited in mandatory attribution.
pub const CRAWL4AI_REPOSITORY_URL: &str = "https://github.com/unclecode/crawl4ai";

/// Held arm status entry recorded on the Benchmark Nutrition Label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NutritionHeldArm {
    /// Held competitor arm identifier.
    pub arm: String,
    /// Human-readable hold status (`held until <date>: maintainers' review` or `held: not announced`).
    pub hold_label: String,
}

/// Per-arm nutrition summary row (figures strictly withheld when the arm is held).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NutritionLabelArmSummary {
    /// Arm identifier.
    pub arm: String,
    /// Display product name (`Goodfetch Collie`, `Goodfetch Foxhound`, or competitor).
    pub product: String,
    /// Pinned release version.
    pub version: String,
    /// Canonical SHA-256 configuration digest.
    pub config_digest: String,
    /// Maintainer review hold status.
    pub hold_status: HoldStatus,
    /// Human-readable hold label.
    pub hold_label: String,
    /// Total cells published for this arm (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cells_count: Option<usize>,
    /// Total verified deliveries across cells (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_results: Option<u64>,
    /// Total false-success count across cells (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub false_success_count: Option<u64>,
    /// Worst (minimum) cell completion rate across cells (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_completion_rate: Option<f64>,
    /// Worst feasibility status observed across this arm's cells (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_feasibility: Option<FeasibilityStatus>,
    /// Representative compute cost `$/1,000 verified` (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_usd_per_1k_verified: Option<CostValue>,
    /// Representative dedicated host rental `$/1,000 verified` (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_host_usd_per_1k_verified: Option<CostValue>,
}

/// Structured Benchmark Nutrition Label emitted on every published report
/// (`nutrition-label.json`, `summary.json`, `compare/report.json`, and `compare/report.md`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkNutritionLabel {
    /// Schema version (`goodfetch-bench.nutrition-label.v1`).
    pub schema_version: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Version or inter-version commit folder label.
    pub target_label: String,
    /// Run Git commit SHA.
    pub commit: String,
    /// Products covered (`Goodfetch Collie`, `Goodfetch Foxhound`).
    pub products: Vec<String>,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    pub host_hard_hash: String,
    /// Named machine description.
    pub hardware: String,
    /// Operating system release.
    pub os: String,
    /// Kernel version.
    pub kernel: String,
    /// CPU brand/model.
    pub cpu_model: String,
    /// Logical CPU count.
    pub logical_cpus: usize,
    /// Execution class (`strict-exclusive` required for publication).
    pub execution_class: ExecutionClass,
    /// Active OS core-isolation mode label.
    pub core_isolation: String,
    /// Active network shaper mode label.
    pub network_shaper: String,
    /// Active margin convention (`literal_reference_relative`).
    pub margin_convention: MarginConvention,
    /// Fixed product ROPE margin `m` (for example `0.05`).
    pub rope_delta: f64,
    /// Confirmatory family-wise significance level `alpha`.
    pub alpha: f64,
    /// Effective minimum paired blocks enforced during publication.
    pub min_blocks: usize,
    /// Single unified Holm-Bonferroni family size `m`.
    pub holm_family_size: usize,
    /// Hard Level 4 verified validity feasibility floor (`0.95`).
    pub feasibility_floor: f64,
    /// Level 4 multi-objective scoring policy (always `pareto_6d_hypervolume`).
    pub pareto_scoring_policy: ParetoScoringPolicy,
    /// Versioned compute Price table identifier.
    pub price_table_version: String,
    /// Effective date of the compute Price table.
    pub price_table_effective_date: String,
    /// Public source reference of the compute Price table.
    pub price_table_source: String,
    /// Always `true`: every failed/timed-out/retried attempt is priced in total cost.
    pub failed_attempts_priced_in_numerator: bool,
    /// Always `true`: only independently verified deliveries enter the cost divisor.
    pub verified_deliveries_only_divisor: bool,
    /// Whether `calibration.toml` was empirically calibrated (`true` required for publish).
    pub calibrated: bool,
    /// Calibration provenance label.
    pub calibration_source: String,
    /// Calibrated paired-block floor.
    pub calibration_blocks: u32,
    /// Number of A/A calibration replicates tested (when recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_replicates_tested: Option<usize>,
    /// False positives observed across A/A calibration replicates (when recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_false_positives: Option<usize>,
    /// Interleaved `--redo` retry disclosure.
    pub redo_disclosure: RedoDisclosure,
    /// Total arms present in the run.
    pub total_arms: usize,
    /// Number of arms whose figures are currently published.
    pub published_arms: usize,
    /// Arms currently held under 14-day maintainer review.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_arms: Vec<NutritionHeldArm>,
    /// Number of dependent best-rival or Pareto conclusions currently deferred due to holds.
    pub deferred_conclusions: usize,
    /// Per-arm nutrition summary rows.
    pub arm_summaries: Vec<NutritionLabelArmSummary>,
}

/// Exact commands recorded inside the ACM reproducibility bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmExactCommands {
    /// Exact campaign invocation recorded on `HostIdentity`.
    pub reproduction_command: String,
    /// Exact `goodfetch-bench publish` invocation reproducing this report.
    pub publish_command: String,
    /// Deterministic Proving ground seed.
    pub proving_ground_seed: u64,
}

/// Build provenance and shipped-binary `BuildInfo` recorded inside the ACM reproducibility bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmBuildInfo {
    /// Global allocator recorded on `HostIdentityHard`.
    pub allocator: String,
    /// Cargo optimization profile recorded on `HostIdentityHard`.
    pub build_profile: String,
    /// Profile-guided optimization disclosure.
    pub pgo: PgoDisclosure,
    /// Linker symbol-ordering disclosure.
    pub symbol_ordering: OptimizationFlag,
    /// Verified shipped `Base` binary `--build-info-json` payload (when recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipped_base: Option<VerifiedShippedBinary>,
    /// Verified shipped `Peak` binary `--build-info-json` payload (when recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipped_peak: Option<VerifiedShippedBinary>,
    /// Pinned versions recorded for every arm in the campaign.
    pub pinned_versions: BTreeMap<String, String>,
}

/// Empirical A/A calibration proof recorded inside the ACM reproducibility bundle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcmCalibrationProof {
    /// Validated calibrated configuration (`calibrated == true`).
    pub config: CalibrationConfig,
    /// SHA-256 digest of the canonical serialized calibration configuration.
    pub config_sha256: String,
}

/// Maintainer review-window record inside the ACM reproducibility bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmReviewWindowRecord {
    /// Arm identifier.
    pub arm: String,
    /// Pinned release version.
    pub version: String,
    /// Canonical SHA-256 configuration digest.
    pub config_digest: String,
    /// Evaluated hold status on the publication date.
    pub hold_status: HoldStatus,
    /// Human-readable hold label.
    pub hold_label: String,
}

/// Raw trial data section of the standalone ACM reproducibility bundle
/// (`reproducibility-bundle.json`), keeping held competitors strictly withheld.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcmRawTrialData {
    /// Digest-linked `trials-raw.ndjson` release asset (redacted, held arms withheld).
    pub trials_asset: ReleaseAssetEntry,
    /// Repository-relative path to `compare/trials.json`.
    pub trials_json_path: String,
    /// Total active trials in the run.
    pub total_active_trials: usize,
    /// Published raw trial records (first-party + non-held competitors only).
    pub published_trials: Vec<Layer3TrialRecord>,
    /// Held competitor arms withheld from raw trial data alongside their review status.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held_competitors: BTreeMap<String, String>,
}

/// Self-contained ACM reproducibility bundle written to `bench/results/<id>/reproducibility-bundle.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcmReproducibilityBundle {
    /// Schema version (`goodfetch-bench.acm-reproducibility-bundle.v1`).
    pub schema_version: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Target release version (`None` for inter-version commits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Run Git commit SHA.
    pub commit: String,
    /// Exact rerun and publish commands plus deterministic Proving ground seed.
    pub exact_commands: AcmExactCommands,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    pub host_hard_hash: String,
    /// Full immutable hardware, kernel, governor, THP, and build identity card.
    pub host_identity_hard: HostIdentityHard,
    /// Build metadata and verified shipped-binary `BuildInfo` disclosures.
    pub build_info: AcmBuildInfo,
    /// Calibrated A/A proof parameters and digest.
    pub calibration_proofs: AcmCalibrationProof,
    /// Versioned compute Price table snapshot applied to cost views.
    pub price_table: ComputePriceTable,
    /// SHA-256 digest of the canonical serialized compute Price table.
    pub price_table_sha256: String,
    /// Non-destructive interleaved `--redo` retry disclosure.
    pub redo_disclosure: RedoDisclosure,
    /// SHA-256 digest of the predeclared `ClaimsManifest`.
    pub claims_manifest_sha256: String,
    /// Single unified Holm-Bonferroni family size `m`.
    pub holm_family_size: usize,
    /// Maintainer review-window evaluation per arm.
    pub review_windows: Vec<AcmReviewWindowRecord>,
    /// Raw trial data (asset digest link + non-held raw trial records).
    pub raw_trial_data: AcmRawTrialData,
}

/// Compact ACM reproducibility summary embedded in `summary.json` and `compare/report.json`
/// pointing to the full self-contained `reproducibility-bundle.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcmReproducibilitySummary {
    /// Schema version (`goodfetch-bench.acm-reproducibility-bundle.v1`).
    pub schema_version: String,
    /// Repository-relative path to `reproducibility-bundle.json`.
    pub bundle_path: String,
    /// SHA-256 digest of the written `reproducibility-bundle.json` file.
    pub bundle_sha256: String,
    /// Exact rerun and publish commands plus deterministic Proving ground seed.
    pub exact_commands: AcmExactCommands,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    pub host_hard_hash: String,
    /// Full immutable `HostIdentityHard`.
    pub host_identity_hard: HostIdentityHard,
    /// Build metadata and verified shipped-binary `BuildInfo`.
    pub build_info: AcmBuildInfo,
    /// Empirical calibration proofs and digest.
    pub calibration_proofs: AcmCalibrationProof,
    /// Versioned compute Price table snapshot.
    pub price_table: ComputePriceTable,
    /// Non-destructive interleaved `--redo` disclosure.
    pub redo_disclosure: RedoDisclosure,
    /// Digest-linked raw trial data release asset (`trials-raw.ndjson`).
    pub raw_trial_data_asset: ReleaseAssetEntry,
    /// Number of raw trials published in the bundle (non-held arms).
    pub published_trial_count: usize,
    /// Held competitor arms withheld from raw trial data.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held_competitors: BTreeMap<String, String>,
}

/// Mandatory prominent `Crawl4AI` attribution notice emitted whenever `crawl4ai`
/// trials appear in a published report (Apache-2.0 with `Crawl4AI` attribution addendum).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crawl4AiAttribution {
    /// Upstream project display name (`Crawl4AI`).
    pub project_name: String,
    /// Upstream repository URL (`https://github.com/unclecode/crawl4ai`).
    pub repository_url: String,
    /// License and attribution addendum reference.
    pub license: String,
    /// Pinned `Crawl4AI` release version included in the run.
    pub pinned_version: String,
    /// Active `Crawl4AI` trial count present in the campaign.
    pub active_trials: usize,
    /// Prominent attribution statement rendered verbatim in published Markdown reports.
    pub notice: String,
}

/// Returns `true` when `arm` identifies the `Crawl4AI` comparator.
#[must_use]
pub fn is_crawl4ai_arm(arm: &str) -> bool {
    let lower = arm.trim().to_ascii_lowercase();
    lower == "crawl4ai" || lower.starts_with("crawl4ai-") || lower.starts_with("crawl4ai_")
}

/// Builds the mandatory [`Crawl4AiAttribution`] when any active `crawl4ai` trial
/// appears in `trials`, or returns `None` when `crawl4ai` is absent.
#[must_use]
pub fn build_crawl4ai_attribution(
    trials: &[Layer3TrialRecord],
    arm_configs: &[PublishedArmConfiguration],
) -> Option<Crawl4AiAttribution> {
    let crawl4ai_trials: Vec<&Layer3TrialRecord> = trials
        .iter()
        .filter(|t| t.is_active() && is_crawl4ai_arm(&t.key.arm))
        .collect();
    if crawl4ai_trials.is_empty() {
        return None;
    }
    let pinned_version = arm_configs
        .iter()
        .find(|cfg| is_crawl4ai_arm(&cfg.arm))
        .map(|cfg| cfg.version.clone())
        .or_else(|| {
            crawl4ai_trials
                .first()
                .map(|t| t.key.product_version.clone())
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let notice = format!(
        "This benchmark report includes measurements of Crawl4AI (v{pinned_version}, {CRAWL4AI_REPOSITORY_URL}), \
         licensed under Apache-2.0 with the Crawl4AI Attribution Requirement addendum. \
         Crawl4AI is evaluated strictly as an unmodified external comparator via its documented configuration \
         and is prominently attributed here per its license terms."
    );
    Some(Crawl4AiAttribution {
        project_name: "Crawl4AI".to_owned(),
        repository_url: CRAWL4AI_REPOSITORY_URL.to_owned(),
        license: "Apache-2.0 (with Crawl4AI Attribution Requirement addendum)".to_owned(),
        pinned_version,
        active_trials: crawl4ai_trials.len(),
        notice,
    })
}

/// Inputs required to assemble the Benchmark Nutrition Label.
pub(crate) struct NutritionLabelInputs<'a> {
    pub published_date: IsoDate,
    pub target_label: &'a str,
    pub commit: &'a str,
    pub products: &'a [String],
    pub host: &'a HostIdentity,
    pub execution_class: ExecutionClass,
    pub calibration: &'a CalibrationConfig,
    pub min_blocks: usize,
    pub holm_family_size: usize,
    pub price_table: &'a ComputePriceTable,
    pub redo_disclosure: &'a RedoDisclosure,
    pub arm_configs: &'a [PublishedArmConfiguration],
    pub cells: &'a [PublishedCellRow],
    pub best_rival_conclusions: &'a [BestRivalConclusion],
    pub level4_pareto_6d: &'a [Level4ParetoScope],
}

/// Builds the structured [`BenchmarkNutritionLabel`] for a published report.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "nutrition label aggregates per-arm hold-respecting totals alongside full host, calibration, price-table, and review disclosures"
)]
pub(crate) fn build_nutrition_label(inputs: &NutritionLabelInputs<'_>) -> BenchmarkNutritionLabel {
    let mut cells_by_arm: BTreeMap<&str, Vec<&PublishedCellRow>> = BTreeMap::new();
    for cell in inputs.cells {
        cells_by_arm
            .entry(cell.arm.as_str())
            .or_default()
            .push(cell);
    }

    let mut held_arms = Vec::new();
    let mut arm_summaries = Vec::with_capacity(inputs.arm_configs.len());
    let mut published_arms = 0usize;

    for cfg in inputs.arm_configs {
        if cfg.hold_status.is_held() {
            held_arms.push(NutritionHeldArm {
                arm: cfg.arm.clone(),
                hold_label: cfg.hold_label.clone(),
            });
            arm_summaries.push(NutritionLabelArmSummary {
                arm: cfg.arm.clone(),
                product: cfg.product.display_name().to_owned(),
                version: cfg.version.clone(),
                config_digest: cfg.config_digest.clone(),
                hold_status: cfg.hold_status,
                hold_label: cfg.hold_label.clone(),
                cells_count: None,
                verified_results: None,
                false_success_count: None,
                min_completion_rate: None,
                worst_feasibility: None,
                compute_usd_per_1k_verified: None,
                dedicated_host_usd_per_1k_verified: None,
            });
            continue;
        }
        published_arms += 1;
        let arm_cells = cells_by_arm
            .get(cfg.arm.as_str())
            .map_or(&[][..], Vec::as_slice);
        let mut verified_sum = 0u64;
        let mut false_sum = 0u64;
        let mut min_completion: Option<f64> = None;
        let mut worst_feas = FeasibilityStatus::MeetsFloor;
        let mut saw_view = false;
        let mut first_compute_cost: Option<CostValue> = None;
        let mut first_host_cost: Option<CostValue> = None;

        for cell in arm_cells {
            if let Some(views) = &cell.views {
                saw_view = true;
                verified_sum = verified_sum.saturating_add(views.view1_raw.verified_results);
                false_sum = false_sum.saturating_add(views.view1_raw.false_success_count);
                min_completion = Some(
                    min_completion.map_or(views.completion_rate, |m| m.min(views.completion_rate)),
                );
                worst_feas = worse_feasibility(worst_feas, views.feasibility);
                if first_compute_cost.is_none() {
                    first_compute_cost = Some(views.view4_compute_density.usd_per_1k_verified);
                }
                if first_host_cost.is_none() {
                    first_host_cost = Some(views.view3_dedicated_host.usd_per_1k_verified);
                }
            }
        }

        arm_summaries.push(NutritionLabelArmSummary {
            arm: cfg.arm.clone(),
            product: cfg.product.display_name().to_owned(),
            version: cfg.version.clone(),
            config_digest: cfg.config_digest.clone(),
            hold_status: cfg.hold_status,
            hold_label: cfg.hold_label.clone(),
            cells_count: Some(arm_cells.len()),
            verified_results: saw_view.then_some(verified_sum),
            false_success_count: saw_view.then_some(false_sum),
            min_completion_rate: min_completion,
            worst_feasibility: saw_view.then_some(worst_feas),
            compute_usd_per_1k_verified: first_compute_cost,
            dedicated_host_usd_per_1k_verified: first_host_cost,
        });
    }

    let deferred_best = inputs
        .best_rival_conclusions
        .iter()
        .filter(|c| matches!(c.status, DependentConclusionStatus::Deferred { .. }))
        .count();
    let deferred_pareto = inputs
        .level4_pareto_6d
        .iter()
        .filter(|c| matches!(c.status, DependentConclusionStatus::Deferred { .. }))
        .count();

    BenchmarkNutritionLabel {
        schema_version: NUTRITION_LABEL_SCHEMA_VERSION.to_owned(),
        published_date: inputs.published_date,
        target_label: inputs.target_label.to_owned(),
        commit: inputs.commit.to_owned(),
        products: inputs.products.to_vec(),
        host_hard_hash: inputs.host.host_hard_hash.clone(),
        hardware: inputs.host.soft.hardware.clone(),
        os: inputs.host.hard.os.clone(),
        kernel: inputs.host.hard.kernel.clone(),
        cpu_model: inputs.host.hard.cpu_model.clone(),
        logical_cpus: inputs.host.hard.logical_cpus,
        execution_class: inputs.execution_class,
        core_isolation: inputs.host.capabilities.core_isolation.label().to_owned(),
        network_shaper: inputs.host.network_shaper_mode.label().to_owned(),
        margin_convention: MarginConvention::current(),
        rope_delta: inputs.calibration.rope_delta,
        alpha: inputs.calibration.alpha,
        min_blocks: inputs.min_blocks,
        holm_family_size: inputs.holm_family_size,
        feasibility_floor: COMPLETION_FEASIBILITY_FLOOR,
        pareto_scoring_policy: ParetoScoringPolicy::Pareto6dHypervolume,
        price_table_version: inputs.price_table.version.clone(),
        price_table_effective_date: inputs.price_table.effective_date.clone(),
        price_table_source: inputs.price_table.source.clone(),
        failed_attempts_priced_in_numerator: true,
        verified_deliveries_only_divisor: true,
        calibrated: inputs.calibration.calibrated,
        calibration_source: inputs.calibration.source.clone(),
        calibration_blocks: inputs.calibration.blocks,
        aa_replicates_tested: inputs.calibration.aa_replicates_tested,
        aa_false_positives: inputs.calibration.aa_false_positives,
        redo_disclosure: inputs.redo_disclosure.clone(),
        total_arms: inputs.arm_configs.len(),
        published_arms,
        held_arms,
        deferred_conclusions: deferred_best + deferred_pareto,
        arm_summaries,
    }
}

const fn worse_feasibility(a: FeasibilityStatus, b: FeasibilityStatus) -> FeasibilityStatus {
    match (a, b) {
        (FeasibilityStatus::Unavailable, _) | (_, FeasibilityStatus::Unavailable) => {
            FeasibilityStatus::Unavailable
        }
        (FeasibilityStatus::BelowFloor, _) | (_, FeasibilityStatus::BelowFloor) => {
            FeasibilityStatus::BelowFloor
        }
        (FeasibilityStatus::MeetsFloor, FeasibilityStatus::MeetsFloor) => {
            FeasibilityStatus::MeetsFloor
        }
    }
}

/// Inputs required to assemble the ACM reproducibility bundle.
pub(crate) struct AcmBundleInputs<'a> {
    pub published_date: IsoDate,
    pub version: Option<&'a str>,
    pub commit: &'a str,
    pub folder_name: &'a str,
    pub proving_ground_seed: u64,
    pub host: &'a HostIdentity,
    pub calibration: &'a CalibrationConfig,
    pub price_table: &'a ComputePriceTable,
    pub redo_disclosure: &'a RedoDisclosure,
    pub claims_manifest: &'a ClaimsManifest,
    pub arm_configs: &'a [PublishedArmConfiguration],
    pub trial_summary: &'a PublishedTrialSummary,
    pub trials_asset: &'a ReleaseAssetEntry,
}

/// Builds the self-contained [`AcmReproducibilityBundle`] containing exact
/// commands, `HostIdentityHard`, `BuildInfo`, calibration proofs, versioned
/// Price table, `--redo` disclosures, review windows, and non-held raw trial data.
#[must_use]
pub(crate) fn build_acm_reproducibility_bundle(
    inputs: &AcmBundleInputs<'_>,
) -> AcmReproducibilityBundle {
    let publish_command = inputs.version.map_or_else(
        || {
            format!(
                "goodfetch-bench publish --run-dir <run_dir> --commit {} --date {} --seed {}",
                inputs.commit, inputs.published_date, inputs.proving_ground_seed
            )
        },
        |v| {
            format!(
                "goodfetch-bench publish --run-dir <run_dir> --version {v} --date {} --seed {}",
                inputs.published_date, inputs.proving_ground_seed
            )
        },
    );
    let shipped = ShippedBinariesMetadata::from_host(inputs.host).unwrap_or_default();
    let mut pinned_versions = inputs.host.soft.pinned_versions.clone();
    for cfg in inputs.arm_configs {
        pinned_versions
            .entry(cfg.arm.clone())
            .or_insert_with(|| cfg.version.clone());
    }

    let cal_bytes = serde_json::to_vec(inputs.calibration).unwrap_or_default();
    let price_bytes = serde_json::to_vec(inputs.price_table).unwrap_or_default();
    let claims_bytes = serde_json::to_vec(inputs.claims_manifest).unwrap_or_default();

    let review_windows = inputs
        .arm_configs
        .iter()
        .map(|cfg| AcmReviewWindowRecord {
            arm: cfg.arm.clone(),
            version: cfg.version.clone(),
            config_digest: cfg.config_digest.clone(),
            hold_status: cfg.hold_status,
            hold_label: cfg.hold_label.clone(),
        })
        .collect();

    AcmReproducibilityBundle {
        schema_version: ACM_REPRODUCIBILITY_BUNDLE_SCHEMA_VERSION.to_owned(),
        published_date: inputs.published_date,
        version: inputs.version.map(str::to_owned),
        commit: inputs.commit.to_owned(),
        exact_commands: AcmExactCommands {
            reproduction_command: inputs.host.reproduction_command().to_owned(),
            publish_command,
            proving_ground_seed: inputs.proving_ground_seed,
        },
        host_hard_hash: inputs.host.host_hard_hash.clone(),
        host_identity_hard: inputs.host.hard.clone(),
        build_info: AcmBuildInfo {
            allocator: inputs.host.hard.allocator.clone(),
            build_profile: inputs.host.hard.build_profile.clone(),
            pgo: inputs.host.hard.pgo.clone(),
            symbol_ordering: inputs.host.hard.symbol_ordering,
            shipped_base: shipped.base,
            shipped_peak: shipped.peak,
            pinned_versions,
        },
        calibration_proofs: AcmCalibrationProof {
            config: inputs.calibration.clone(),
            config_sha256: sha256_prefixed(&cal_bytes),
        },
        price_table: inputs.price_table.clone(),
        price_table_sha256: sha256_prefixed(&price_bytes),
        redo_disclosure: inputs.redo_disclosure.clone(),
        claims_manifest_sha256: sha256_prefixed(&claims_bytes),
        holm_family_size: inputs.claims_manifest.claims.len(),
        review_windows,
        raw_trial_data: AcmRawTrialData {
            trials_asset: inputs.trials_asset.clone(),
            trials_json_path: format!("bench/results/{}/compare/trials.json", inputs.folder_name),
            total_active_trials: inputs.trial_summary.total_active_trials,
            published_trials: inputs.trial_summary.published_trials.clone(),
            held_competitors: inputs.trial_summary.held_competitors.clone(),
        },
    }
}

/// Projects the full [`AcmReproducibilityBundle`] into the compact summary
/// embedded in `summary.json` and `compare/report.json`.
#[must_use]
pub(crate) fn summarize_acm_bundle(
    bundle: &AcmReproducibilityBundle,
    bundle_rel_path: &str,
    bundle_sha256: String,
) -> AcmReproducibilitySummary {
    AcmReproducibilitySummary {
        schema_version: bundle.schema_version.clone(),
        bundle_path: bundle_rel_path.to_owned(),
        bundle_sha256,
        exact_commands: bundle.exact_commands.clone(),
        host_hard_hash: bundle.host_hard_hash.clone(),
        host_identity_hard: bundle.host_identity_hard.clone(),
        build_info: bundle.build_info.clone(),
        calibration_proofs: bundle.calibration_proofs.clone(),
        price_table: bundle.price_table.clone(),
        redo_disclosure: bundle.redo_disclosure.clone(),
        raw_trial_data_asset: bundle.raw_trial_data.trials_asset.clone(),
        published_trial_count: bundle.raw_trial_data.published_trials.len(),
        held_competitors: bundle.raw_trial_data.held_competitors.clone(),
    }
}

/// Renders the structured 4-Level Benchmark Mapping Markdown section.
#[expect(
    clippy::too_many_lines,
    reason = "4-Level Markdown renderer keeps Level 1, Level 2 (Self-Ablation + Cross-Tool Parity), Level 3 (Default/Matched), and Level 4 (6D Pareto + HV) cohesive"
)]
pub(crate) fn render_four_level_markdown(md: &mut String, view: &FourLevelBenchmarkView) {
    let _ = writeln!(md, "\n## 4-Level Benchmark Mapping\n");

    // Level 1
    let _ = writeln!(md, "### Level 1 — Atomic Component\n");
    if view.level1_atomic_components.is_empty() {
        let _ = writeln!(md, "_No Level 1 atomic component cells in this run._\n");
    } else {
        render_compact_level_table(md, &view.level1_atomic_components);
    }

    // Level 2
    let _ = writeln!(md, "### Level 2 — Capability / Feature Cell\n");
    let _ = writeln!(md, "#### Self-Ablation\n");
    if view.level2_capability_cells.self_ablation.is_empty() {
        let _ = writeln!(md, "_No Level 2 self-ablation cells in this run._\n");
    } else {
        render_compact_level_table(md, &view.level2_capability_cells.self_ablation);
    }
    let _ = writeln!(md, "#### Cross-Tool Feature Parity\n");
    if view
        .level2_capability_cells
        .cross_tool_feature_parity
        .is_empty()
    {
        let _ = writeln!(
            md,
            "_No Level 2 cross-tool feature parity cells in this run._\n"
        );
    } else {
        render_compact_level_table(md, &view.level2_capability_cells.cross_tool_feature_parity);
    }

    // Level 3
    let _ = writeln!(
        md,
        "### Level 3 — End-to-End Job-to-be-Done (Default & Matched Axes)\n"
    );
    if view.level3_end_to_end_jobs.job_axes_summary.is_empty() {
        let _ = writeln!(md, "_No Level 3 end-to-end job cells in this run._\n");
    } else {
        let _ = writeln!(
            md,
            "| Job family | Size | Compile | Concurrency | Default axis arms | Matched axis arms | Symmetry |"
        );
        let _ = writeln!(md, "|---|---:|---|---:|---|---|---|");
        for job in &view.level3_end_to_end_jobs.job_axes_summary {
            let def_str = if job.default_arms.is_empty() {
                "—".to_owned()
            } else {
                job.default_arms.join(", ")
            };
            let mat_str = if job.matched_arms.is_empty() {
                "—".to_owned()
            } else {
                job.matched_arms.join(", ")
            };
            let sym_str = match job.symmetry {
                AxisSymmetry::Symmetric => "symmetric (Default + Matched)",
                AxisSymmetry::DefaultOnly => "default_only",
                AxisSymmetry::MatchedOnly => "matched_only",
            };
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} |",
                job.family,
                format_size_label(job.workload_size),
                job.compile_axis.label(),
                job.concurrency,
                def_str,
                mat_str,
                sym_str
            );
        }
        let _ = writeln!(md);
    }

    // Level 4
    let _ = writeln!(
        md,
        "### Level 4 — 6D Pareto Frontier & Hypervolume (>= 95% Validity Floor)\n"
    );
    let _ = writeln!(
        md,
        "_Scoring policy: `pareto_6d_hypervolume` (hard `>= 95%` verified validity feasibility floor; linear weighted composite scoring rejected)._\n"
    );
    if view.level4_pareto_6d.is_empty() {
        let _ = writeln!(md, "_No Level 4 6D Pareto scopes in this run._\n");
    } else {
        let _ = writeln!(
            md,
            "| Family | Size | Axes | Concurrency | Frontier arms | Hypervolume (HV) | Infeasible (<95% / excluded) | Status |"
        );
        let _ = writeln!(md, "|---|---:|---|---:|---|---:|---|---|");
        for scope in &view.level4_pareto_6d {
            let axes = format!(
                "{} x {}",
                scope.compile_axis.label(),
                scope.guarantee_axis.label()
            );
            let (frontier_col, hv_col, status_col) = match &scope.status {
                DependentConclusionStatus::Published => (
                    if scope.frontier_arms.is_empty() {
                        "none feasible".to_owned()
                    } else {
                        scope.frontier_arms.join(", ")
                    },
                    scope
                        .hypervolume
                        .map_or_else(|| "n/a".to_owned(), |hv| format!("{hv:.6}")),
                    "published".to_owned(),
                ),
                DependentConclusionStatus::Deferred { held_arms, .. } => (
                    "—".to_owned(),
                    "—".to_owned(),
                    format!("deferred (held: {})", held_arms.join(", ")),
                ),
                DependentConclusionStatus::Unavailable { reason } => (
                    "—".to_owned(),
                    "unavailable".to_owned(),
                    format!("unavailable ({reason})"),
                ),
            };
            let infeas_col = if scope.infeasible_arms.is_empty() {
                "none".to_owned()
            } else {
                scope
                    .infeasible_arms
                    .iter()
                    .map(|n| format!("{} ({})", n.arm_label, n.reasons.join("+")))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                scope.family,
                format_size_label(scope.workload_size),
                axes,
                scope.concurrency,
                frontier_col,
                hv_col,
                infeas_col,
                status_col
            );
        }
        let _ = writeln!(md);
    }
}

fn render_compact_level_table(md: &mut String, rows: &[PublishedCellRow]) {
    let _ = writeln!(
        md,
        "| Family | Product / Arm | Axes | Size | Concurrency | Completion | Feasibility | Verified/s | Peak sum(PSS) | Compute $/1k | Status |"
    );
    let _ = writeln!(md, "|---|---|---|---:|---:|---|---|---:|---:|---:|---|");
    for cell in rows {
        let axes = format!(
            "{} x {}",
            cell.compile_axis.label(),
            cell.guarantee_axis.label()
        );
        let label = if cell.product == cell.arm {
            cell.arm.clone()
        } else {
            format!("{} (`{}`)", cell.product, cell.arm)
        };
        if let Some(views) = &cell.views {
            let completion = format_completion_with_ci(
                views.blocks_completed,
                views.blocks_total,
                views.completion_rate,
                cell.completion_ci95,
            );
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} | {:.2} | {} | {} | {} |",
                cell.family,
                label,
                axes,
                format_size_label(cell.workload_size),
                cell.concurrency,
                completion,
                format_feasibility_label(views.feasibility),
                views.view1_raw.throughput_verified_per_sec,
                format_memory_metric_mib(&views.view2_per_verified.peak_sum_pss_bytes),
                views
                    .view4_compute_density
                    .usd_per_1k_verified
                    .format_markdown(),
                cell.hold_label
            );
        } else {
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | — | — | — | — | — | {} |",
                cell.family,
                label,
                axes,
                format_size_label(cell.workload_size),
                cell.concurrency,
                cell.hold_label
            );
        }
    }
    let _ = writeln!(md);
}

/// Renders the structured Benchmark Nutrition Label Markdown section.
pub(crate) fn render_nutrition_label_markdown(md: &mut String, label: &BenchmarkNutritionLabel) {
    let _ = writeln!(md, "\n## Benchmark Nutrition Label\n");
    let _ = writeln!(md, "| Disclosure field | Value |");
    let _ = writeln!(md, "|---|---|");
    let _ = writeln!(md, "| Schema | `{}` |", label.schema_version);
    let _ = writeln!(
        md,
        "| Host (`HostIdentityHard`) | {} ({}, {}, {} logical CPUs; `{}`) |",
        label.hardware, label.cpu_model, label.os, label.logical_cpus, label.host_hard_hash
    );
    let _ = writeln!(
        md,
        "| Execution & isolation | `{}` / `{}` / shaper `{}` |",
        label.execution_class.label(),
        label.core_isolation,
        label.network_shaper
    );
    let _ = writeln!(
        md,
        "| Statistical contract | `{}` (ROPE `±{:.1}%`, `α = {}`, `min_blocks = {}`, Holm `m = {}`) |",
        label.margin_convention.label(),
        label.rope_delta * 100.0,
        label.alpha,
        label.min_blocks,
        label.holm_family_size
    );
    let _ = writeln!(
        md,
        "| Level 4 Pareto & floor | `{}` (hard `>= {:.0}%` verified validity floor; linear weighted scoring rejected) |",
        label.pareto_scoring_policy.label(),
        label.feasibility_floor * 100.0
    );
    let _ = writeln!(
        md,
        "| Compute Price table | `{}` (effective {}, failed/timed-out attempts priced in numerator, verified deliveries only in divisor) |",
        label.price_table_version, label.price_table_effective_date
    );
    let _ = writeln!(
        md,
        "| Calibration | calibrated={}, source=`{}`, blocks={} |",
        label.calibrated, label.calibration_source, label.calibration_blocks
    );
    let _ = writeln!(
        md,
        "| Interleaved `--redo` | {} block(s) ({} trial(s), {} archived) |",
        label.redo_disclosure.total_redo_blocks,
        label.redo_disclosure.total_redo_trials,
        label.redo_disclosure.archived_trials
    );
    let held_summary = if label.held_arms.is_empty() {
        "none".to_owned()
    } else {
        label
            .held_arms
            .iter()
            .map(|h| format!("`{}` ({})", h.arm, h.hold_label))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(
        md,
        "| Maintainer review status | {}/{} arms published; held: {}; deferred conclusions: {} |\n",
        label.published_arms, label.total_arms, held_summary, label.deferred_conclusions
    );
}

/// Renders the structured ACM Reproducibility Bundle Markdown section.
pub(crate) fn render_acm_bundle_markdown(md: &mut String, summary: &AcmReproducibilitySummary) {
    let _ = writeln!(md, "\n## ACM Reproducibility Bundle\n");
    let _ = writeln!(
        md,
        "- **Bundle artifact:** [`{}`]({}) (`{}`)",
        summary.bundle_path, summary.bundle_path, summary.bundle_sha256
    );
    let _ = writeln!(
        md,
        "- **Exact rerun command:** `{}`",
        summary.exact_commands.reproduction_command
    );
    let _ = writeln!(
        md,
        "- **Exact publish command:** `{}` (Proving ground seed `{}`)",
        summary.exact_commands.publish_command, summary.exact_commands.proving_ground_seed
    );
    let _ = writeln!(
        md,
        "- **`HostIdentityHard`:** `{}` (`{}`, `{}`, kernel `{}`)",
        summary.host_hard_hash,
        summary.host_identity_hard.arch,
        summary.host_identity_hard.os,
        summary.host_identity_hard.kernel
    );
    let _ = writeln!(
        md,
        "- **`BuildInfo`:** profile=`{}`, allocator=`{}`, pgo=`{}`, symbol_ordering=`{}`",
        summary.build_info.build_profile,
        summary.build_info.allocator,
        summary.build_info.pgo.label(),
        summary.build_info.symbol_ordering.label()
    );
    let _ = writeln!(
        md,
        "- **Calibration proofs:** calibrated=`{}`, source=`{}`, blocks={}, digest=`{}`",
        summary.calibration_proofs.config.calibrated,
        summary.calibration_proofs.config.source,
        summary.calibration_proofs.config.blocks,
        summary.calibration_proofs.config_sha256
    );
    let _ = writeln!(
        md,
        "- **Compute Price table:** `{}` (effective {})",
        summary.price_table.version, summary.price_table.effective_date
    );
    let _ = writeln!(
        md,
        "- **`--redo` disclosures:** {} redone block(s), {} archived trial(s)",
        summary.redo_disclosure.total_redo_blocks, summary.redo_disclosure.archived_trials
    );
    let _ = writeln!(
        md,
        "- **Raw trial data:** [{}]({}) (`{}`, {} published trial(s), {} held arm(s) withheld)\n",
        summary.raw_trial_data_asset.name,
        summary.raw_trial_data_asset.url,
        summary.raw_trial_data_asset.sha256,
        summary.published_trial_count,
        summary.held_competitors.len()
    );
}

/// Renders the mandatory prominent `Crawl4AI` attribution section when `crawl4ai`
/// trials are present; renders nothing when `attribution` is `None`.
pub(crate) fn render_crawl4ai_attribution_markdown(
    md: &mut String,
    attribution: Option<&Crawl4AiAttribution>,
) {
    let Some(attr) = attribution else {
        return;
    };
    let _ = writeln!(md, "\n## Crawl4AI Attribution\n");
    let _ = writeln!(md, "> **{}**", attr.notice);
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "- **Project:** [{}]({})",
        attr.project_name, attr.repository_url
    );
    let _ = writeln!(md, "- **Pinned version:** `{}`", attr.pinned_version);
    let _ = writeln!(md, "- **License:** {}", attr.license);
    let _ = writeln!(
        md,
        "- **Active trials in report:** {}\n",
        attr.active_trials
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crawl4ai_attribution_is_emitted_when_present_and_omitted_when_absent() {
        assert!(is_crawl4ai_arm("crawl4ai"));
        assert!(is_crawl4ai_arm("Crawl4AI"));
        assert!(is_crawl4ai_arm("crawl4ai-matched"));
        assert!(!is_crawl4ai_arm("crawlee-js"));
        assert!(!is_crawl4ai_arm("foxhound"));

        let mut md_absent = String::new();
        render_crawl4ai_attribution_markdown(&mut md_absent, None);
        assert_eq!(md_absent, "");

        let attr = Crawl4AiAttribution {
            project_name: "Crawl4AI".to_owned(),
            repository_url: CRAWL4AI_REPOSITORY_URL.to_owned(),
            license: "Apache-2.0 (with Crawl4AI Attribution Requirement addendum)".to_owned(),
            pinned_version: "0.9.6".to_owned(),
            active_trials: 12,
            notice: "Crawl4AI attribution notice".to_owned(),
        };
        let mut md_present = String::new();
        render_crawl4ai_attribution_markdown(&mut md_present, Some(&attr));
        assert!(md_present.contains("## Crawl4AI Attribution"));
        assert!(md_present.contains(CRAWL4AI_REPOSITORY_URL));
        assert!(md_present.contains("0.9.6"));
        assert!(md_present.contains("Apache-2.0"));
    }
}
