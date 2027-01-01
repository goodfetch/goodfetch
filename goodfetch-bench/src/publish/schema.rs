//! Published benchmark artifact schemas, request options, and publication
//! outcome records (ADRs 0025, 0032, 0094, 0097; #4674, #4787, #4791).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::four_level::FourLevelBenchmarkView;
use super::nutrition::{
    AcmReproducibilityBundle, AcmReproducibilitySummary, BenchmarkNutritionLabel,
    Crawl4AiAttribution,
};
use super::pareto::ParetoScoringPolicy;
use super::price_table::ComputePriceTable;
use super::review::HoldStatus;
use super::types::IsoDate;
use crate::calibration::MarginConvention;
use crate::compare::UnsupportedRivalRecord;
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::identity::HostIdentity;
use crate::stats::{
    ClaimsManifest, MIN_EXPLORATORY_BLOCKS, PrimaryMetric, StandingComparison, StandingVerdict,
    WilsonInterval,
};
use crate::trial_schema::{Layer3TrialRecord, RedoInvalidationReason};
pub use crate::types::ArmProductKind;
use crate::types::{ExcludedRecoveryTool, NetworkLatencyProfile};
use crate::views::{CellThreePlusOneViews, JobConstraints};

/// Optional harness-only correction metadata attached when a version's run
/// commit differs from the version's commit strictly in harness files (`#2452`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCorrection {
    /// Original version commit SHA.
    pub version_commit: String,
    /// Corrected harness run commit SHA.
    pub run_commit: String,
    /// Date (`YYYY-MM-DD`) of the harness correction publication.
    pub date: IsoDate,
    /// Public link to the harness correction commit or pull request.
    pub link: String,
    /// Harness files changed between `version_commit` and `run_commit`.
    pub changed_files: Vec<String>,
    /// Prior dated report folder preserved unmodified when this correction was written
    /// as a separate dated edition (`#4791`, ADR 0025).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_edition_folder: Option<String>,
}

/// Publication status of a multi-arm conclusion (best-rival ranking or Pareto frontier)
/// that may depend on competitor rows under 14-day maintainer review (`#4791`, ADR 0025).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DependentConclusionStatus {
    /// Every arm participating in this scope is disclosed; the conclusion is published.
    Published,
    /// One or more arms participating in this scope are held under maintainer review;
    /// dependent conclusions are deferred until disclosure while preserving the full Holm family.
    Deferred {
        /// Held arm identifier(s) whose withheld evidence defers this conclusion.
        held_arms: Vec<String>,
        /// Human-readable deferral explanation.
        reason: String,
    },
    /// An input such as a unit price, simultaneous PSS or verified delivery is unavailable.
    Unavailable {
        /// Human-readable unavailability explanation.
        reason: String,
    },
}

/// Declares a flat cell-scope conclusion DTO (`BestRivalConclusion` or
/// `ParetoFrontierConclusion`) sharing identical top-level scope keys without
/// `#[serde(flatten)]` (ADR 0025, `#4791`).
macro_rules! define_conclusion_scope_struct {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            $(
                $(#[$field_meta:meta])*
                pub $field:ident: $ty:ty,
            )*
        }
    ) => {
        $(#[$meta])*
        pub struct $name {
            /// Family / scenario name.
            pub family: String,
            /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
            #[serde(default)]
            pub host_hard_hash: String,
            /// Symmetric adapter lifecycle (`cold` or `warm`).
            pub lifecycle: LifecycleKind,
            /// Deterministic workload configuration digest.
            #[serde(default)]
            pub workload_digest: String,
            /// Declared workload size (for example page count).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub workload_size: Option<u64>,
            /// Compile axis (`base` or `peak`).
            pub compile_axis: CompileAxis,
            /// Guarantee axis (`default` or `matched`).
            pub guarantee_axis: GuaranteeAxis,
            /// Declared settings/controls profile.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub settings_profile: Option<String>,
            /// Active concurrency.
            pub concurrency: u32,
            /// Network latency profile for this scope.
            #[serde(default)]
            pub network_profile: crate::types::NetworkLatencyProfile,
            $(
                $(#[$field_meta])*
                pub $field: $ty,
            )*
        }
    };
}

define_conclusion_scope_struct! {
    /// Best-rival comparative conclusion for one full cell scope (`#4791`, ADR 0025).
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct BestRivalConclusion {
        /// Primary metric ranked across eligible rivals.
        pub primary_metric: PrimaryMetric,
        /// Published vs deferred status.
        pub status: DependentConclusionStatus,
        /// Winning eligible rival arm identifier (`None` when deferred or no eligible rival exists).
        /// Includes `[allocator]` suffix when an allocator is declared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub best_rival_arm: Option<String>,
        /// Winning eligible rival allocator (`None` when deferred, no eligible rival, or no allocator declared).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub best_rival_allocator: Option<String>,
        /// Winning rival absolute primary metric value (`None` when deferred or unavailable).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub best_rival_value: Option<f64>,
        /// Eligible non-held rival arms evaluated (`empty` when deferred).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub eligible_rivals: Vec<String>,
        /// Arms excluded for reliability, capability, correctness or missing measurements.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub ineligible_rivals: Vec<String>,
    }
}

define_conclusion_scope_struct! {
    /// Non-dominated Pareto frontier conclusion over feasible (`>= 95%` verified completion)
    /// arms for one full cell scope (`#4791`, ADR 0025).
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ParetoFrontierConclusion {
        /// Published vs deferred status.
        pub status: DependentConclusionStatus,
        /// Non-dominated feasible arms on the Pareto frontier (`empty` when deferred).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub frontier_arms: Vec<String>,
        /// Arms excluded from the frontier because completion fell below the 95% feasibility floor or recovery capability lacked.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub infeasible_arms: Vec<String>,
    }
}

/// Declared favorable direction of a performance claim (`story:2-22`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimDirection {
    /// Higher numerical value is better (for example verified pages/sec).
    HigherIsBetter,
    /// Lower numerical value is better (for example wall ms/verified or $/1k).
    LowerIsBetter,
}

/// Kind of digest-linked release asset (ADR 0032).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseAssetKind {
    /// Redacted raw NDJSON trial ledger (with held competitors withheld).
    RawTrials,
    /// Redacted trace log file.
    RedactedTrace,
    /// Redacted Callgrind profile output.
    Callgrind,
}

impl ReleaseAssetKind {
    /// Stable `snake_case` label for Markdown tables.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RawTrials => "raw_trials",
            Self::RedactedTrace => "redacted_trace",
            Self::Callgrind => "callgrind",
        }
    }
}

/// What the paired blocks establish, independently of the direction of the result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClaimInference {
    /// The test ran, including when it could not distinguish the arms.
    Evaluated,
    /// The reliability threshold stopped inference before the ordinal test.
    Unreliable {
        /// Observed completion and the threshold that halted the test.
        reason: String,
    },
    /// A required measurement or enough completed pairs were unavailable.
    Unavailable {
        /// The measurement or resolution missing from the paired comparison.
        reason: String,
    },
}

impl ClaimInference {
    pub(super) fn from_standing(standing: &StandingComparison) -> Self {
        if standing.verdict == StandingVerdict::Unreliable {
            Self::Unreliable {
                reason: standing.reason.clone(),
            }
        } else if !standing.publishable {
            Self::Unavailable {
                reason: standing.reason.clone(),
            }
        } else {
            Self::Evaluated
        }
    }
}

/// A declared performance claim attached to published results (`story:2-22`, `#4787`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedClaim {
    /// Stable claim identifier (for example `foxhound-vs-spider-raw-peak-matched-c16`).
    pub id: String,
    /// Goodfetch Product named by this claim (ADR 0094).
    pub product: String,
    /// Candidate arm identifier (`foxhound`, `collie`, etc.).
    #[serde(default)]
    pub candidate_arm: String,
    /// Family / scenario name.
    pub family: String,
    /// Compile axis (`base` or `peak`).
    #[serde(default = "default_peak_compile_axis")]
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    #[serde(default = "default_matched_guarantee_axis")]
    pub guarantee_axis: GuaranteeAxis,
    /// Active worker concurrency.
    #[serde(default)]
    pub concurrency: u32,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<LifecycleKind>,
    /// Deterministic workload digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_digest: Option<String>,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_hard_hash: Option<String>,
    /// Candidate allocation strategy (`mimalloc`, `system`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_allocator: Option<String>,
    /// Rival allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_allocator: Option<String>,
    /// Candidate build identifier (commit SHA or release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_build: Option<String>,
    /// Rival build identifier (commit SHA or pinned release version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_build: Option<String>,
    /// Primary metric evaluated.
    pub metric: PrimaryMetric,
    /// Rival comparator arm.
    pub comparator: String,
    /// Declared favorable direction (`higher_is_better` or `lower_is_better`).
    pub direction: ClaimDirection,
    /// Minimum relative effect margin `m` (for example `0.05` for 5%).
    pub minimum_effect_delta: f64,
    /// Margin convention applied to this claim (`literal_reference_relative` for current reports;
    /// defaults to `legacy_symmetric_log_delta` when deserializing historical reports).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Inference status and any evidence gap. Omitted while held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference: Option<ClaimInference>,
    /// Statistical or reliability verdict. Omitted when held or unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<StandingVerdict>,
    /// Hold status for the comparator row.
    pub hold_status: HoldStatus,
}

const fn default_peak_compile_axis() -> CompileAxis {
    CompileAxis::Peak
}

const fn default_matched_guarantee_axis() -> GuaranteeAxis {
    GuaranteeAxis::Matched
}

/// One release asset entry linked by SHA-256 digest (ADR 0032).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetEntry {
    /// Asset filename attached to the GitHub Release.
    pub name: String,
    /// Typed asset kind (`raw_trials`, `redacted_trace`, or `callgrind`).
    pub kind: ReleaseAssetKind,
    /// SHA-256 digest (`sha256:<64-lowercase-hex>`).
    pub sha256: String,
    /// Byte length of the staged asset file.
    pub bytes: u64,
    /// Public download URL on the GitHub Release.
    pub url: String,
    /// Whether trace redaction was applied before staging.
    pub redacted: bool,
}

/// Manifest of release assets linked by SHA-256 digest (`release-assets.json`, ADR 0032).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetManifest {
    /// Schema version (`goodfetch-bench.release-assets.v1`).
    pub schema_version: String,
    /// GitHub Release tag holding the attached assets.
    pub release_tag: String,
    /// Date (`YYYY-MM-DD`) of publication.
    pub published_date: IsoDate,
    /// Ordered list of digest-linked release assets.
    pub assets: Vec<ReleaseAssetEntry>,
}

/// Configuration record for one arm in `configurations.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedArmConfiguration {
    /// Arm identifier (`foxhound`, `collie`, `collie-guard-off`, `spider`, etc.).
    pub arm: String,
    /// Typed Product classification (`collie`, `foxhound`, or `competitor`).
    pub product: ArmProductKind,
    /// Pinned release version recorded in the run and verified against lockfile.
    pub version: String,
    /// Canonical SHA-256 digest of crawl program + settings (excluding version bumps).
    pub config_digest: String,
    /// Resolved workspace-relative `competitor.toml` manifest path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// Resolved workspace-relative `licenses.toml` path when present for this competitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licenses_path: Option<String>,
    /// Hold-back evaluation status on the publication date.
    pub hold_status: HoldStatus,
    /// Human-readable hold label (`"published"`, `"held until <date>: maintainers' review"`, or `"held: not announced"`).
    pub hold_label: String,
}

/// Standalone `configurations.json` written to `bench/results/<id>/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedConfigurations {
    /// Schema version (`goodfetch-bench.published.configurations.v1`).
    pub schema_version: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Version or inter-version commit label.
    pub target_label: String,
    /// Proving ground seed recorded for reproducibility (`story:2-26`).
    pub proving_ground_seed: u64,
    /// All arms in the run (Products and competitors).
    pub arms: Vec<PublishedArmConfiguration>,
}

/// Published cell view entry: either full ADR 0025 3+1 views or a named held row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedCellRow {
    /// Campaign identifier.
    pub campaign: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default)]
    pub host_hard_hash: String,
    /// Family / scenario name.
    pub family: String,
    /// Named Product (`Goodfetch Collie` / `Goodfetch Foxhound`) or competitor arm label (ADR 0094).
    pub product: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default = "default_warm_lifecycle")]
    pub lifecycle: LifecycleKind,
    /// Deterministic workload digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Allocation strategy (`system`, `jemalloc`, `mimalloc`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocator: Option<String>,
    /// Active worker concurrency.
    pub concurrency: u32,
    /// Network shaping requested for this cell.
    pub network_profile: NetworkLatencyProfile,
    /// Exclusions determined before measurement, including for held arms.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub descriptive_reasons: BTreeSet<String>,
    /// Public job inputs, excluding all measured values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_constraints: Option<JobConstraints>,
    /// Arm identifier.
    pub arm: String,
    /// Maintainer review hold status.
    pub hold_status: HoldStatus,
    /// Exact human-readable status label.
    pub hold_label: String,
    /// Full ADR 0025 3+1 views (`None` while the competitor row is held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<CellThreePlusOneViews>,
    /// Wilson 95% score confidence interval for unconditional completion rate (`None` while held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_ci95: Option<WilsonInterval>,
}

impl PublishedCellRow {
    /// Held cells retain their profile even while their numeric views are withheld.
    pub(super) fn is_descriptive(&self) -> bool {
        !self.descriptive_reasons.is_empty()
            || self
                .settings_profile
                .as_deref()
                .and_then(crate::types::descriptive_controls)
                .is_some()
    }
}

/// Published standing row: every verdict (including losses and inconclusive),
/// or named with hold status while the rival is in review.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedStandingRow {
    /// Named Goodfetch Product (`Goodfetch Collie` or `Goodfetch Foxhound`, ADR 0094).
    pub product: String,
    /// Family / scenario name.
    pub family: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    #[serde(default = "default_warm_lifecycle")]
    pub lifecycle: LifecycleKind,
    /// Deterministic workload digest.
    #[serde(default)]
    pub workload_digest: String,
    /// Declared workload size (for example page count).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis.
    pub compile_axis: CompileAxis,
    /// Guarantee axis.
    pub guarantee_axis: GuaranteeAxis,
    /// Declared settings/controls profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_profile: Option<String>,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    #[serde(default)]
    pub host_hard_hash: String,
    /// Active concurrency.
    pub concurrency: u32,
    /// Candidate arm identifier.
    pub candidate_arm: String,
    /// Rival arm identifier.
    pub rival_arm: String,
    /// Candidate allocation strategy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_allocator: Option<String>,
    /// Rival allocation strategy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_allocator: Option<String>,
    /// Candidate build identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_build: Option<String>,
    /// Rival build identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rival_build: Option<String>,
    /// Maintainer review hold status for `rival_arm`.
    pub hold_status: HoldStatus,
    /// Exact human-readable status label.
    pub hold_label: String,
    /// Full statistical Standing (`None` while `rival_arm` is held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<StandingComparison>,
    /// Whether a Lachin ordinal worst-rank test actually ran. Omitted while held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal_worst_rank_applied: Option<bool>,
}

/// Standalone `verdicts.json` written to `bench/results/<id>/`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedVerdicts {
    /// Schema version (`goodfetch-bench.published.verdicts.v1`).
    pub schema_version: String,
    /// Publication date (`YYYY-MM-DD`).
    pub published_date: IsoDate,
    /// Target version or inter-version commit label.
    pub target_label: String,
    /// Products reached by this run (`Goodfetch Collie`, `Goodfetch Foxhound`).
    pub products: Vec<String>,
    /// Margin convention applied (`literal_reference_relative` for current reports;
    /// historical reports without this field deserialize as `legacy_symmetric_log_delta`).
    #[serde(default = "MarginConvention::legacy")]
    pub margin_convention: MarginConvention,
    /// Total number of pre-registered claims evaluated in the single unified
    /// Holm-Bonferroni family (preserved unchanged across 14-day holds and disclosures; `#4791`).
    #[serde(default)]
    pub holm_family_size: usize,
    /// All paired Standings (losses and inconclusive included; held rivals named).
    pub standings: Vec<PublishedStandingRow>,
    /// Declared claims linked to published verdicts (`story:2-22`).
    pub claims: Vec<PublishedClaim>,
}

/// Summary of non-destructive interleaved `--redo` retries recorded in raw `trials.ndjson`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedoDisclosure {
    /// Total number of interleaved block re-executions (`redo_generation > 0`).
    pub total_redo_blocks: usize,
    /// Total number of trial records produced with `redo_generation > 0`.
    pub total_redo_trials: usize,
    /// Total number of superseded original trial records archived by `--redo`.
    pub archived_trials: usize,
    /// Maximum `redo_generation` observed across the ledger (`0` when no redos occurred).
    pub max_redo_generation: u32,
    /// Count of redone blocks grouped by mandatory typed [`RedoInvalidationReason`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<RedoInvalidationReason, usize>,
}

/// Declares a flat published report DTO (`PublishedSummary` or
/// `PublishedCompareReport`) sharing identical top-level header, conclusions,
/// and ADR 0025 (`#4674`) enrichment fields without `#[serde(flatten)]`.
macro_rules! define_published_report_struct {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            after_commit {
                $(
                    $(#[$ac_meta:meta])*
                    pub $ac_field:ident: $ac_ty:ty,
                )*
            }
            after_redo {
                $(
                    $(#[$ar_meta:meta])*
                    pub $ar_field:ident: $ar_ty:ty,
                )*
            }
            after_standings {
                $(
                    $(#[$as_meta:meta])*
                    pub $as_field:ident: $as_ty:ty,
                )*
            }
            before_enrichment {
                $(
                    $(#[$be_meta:meta])*
                    pub $be_field:ident: $be_ty:ty,
                )*
            }
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        pub struct $name {
            /// Schema version identifier.
            pub schema_version: String,
            /// Target release version (`Some("0.2.0")`) for versioned runs, `None` for inter-version commits.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub version: Option<String>,
            /// Run Git commit SHA.
            pub commit: String,
            $(
                $(#[$ac_meta])*
                pub $ac_field: $ac_ty,
            )*
            /// Publication date (`YYYY-MM-DD`).
            pub published_date: IsoDate,
            /// Products reached by this run (`Goodfetch Collie`, `Goodfetch Foxhound`, ADR 0094/0097).
            pub products: Vec<String>,
            /// Margin convention applied (`literal_reference_relative` for current reports;
            /// historical reports without this field deserialize as `legacy_symmetric_log_delta`).
            #[serde(default = "MarginConvention::legacy")]
            pub margin_convention: MarginConvention,
            /// Named machine identity card.
            pub host: HostIdentity,
            /// Optional harness-only correction annotation (`#2452`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub harness_correction: Option<HarnessCorrection>,
            /// Summary of non-destructive interleaved `--redo` retries and typed invalidation reasons.
            pub redo_disclosure: RedoDisclosure,
            $(
                $(#[$ar_meta])*
                pub $ar_field: $ar_ty,
            )*
            /// Whole-run published cells (every cell, held rows named).
            pub cells: Vec<PublishedCellRow>,
            /// Requested profiles that could not run, with their capability gaps.
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pub unsupported_rivals: Vec<UnsupportedRivalRecord>,
            /// Whole-run published Standings (losses & inconclusive included, held rows named).
            pub standings: Vec<PublishedStandingRow>,
            $(
                $(#[$as_meta])*
                pub $as_field: $as_ty,
            )*
            /// Total number of pre-registered claims in the single unified Holm-Bonferroni family (`#4791`).
            #[serde(default)]
            pub holm_family_size: usize,
            /// Best-rival comparative conclusions per scope (deferred when any rival in scope is held; `#4791`).
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pub best_rival_conclusions: Vec<BestRivalConclusion>,
            /// Feasible Pareto frontier conclusions per scope (deferred when any arm in scope is held; `#4791`).
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pub pareto_frontier_conclusions: Vec<ParetoFrontierConclusion>,
            /// Rival tools transparently excluded from comparative ranking because they lack required recovery (`#4790`).
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pub excluded_recovery_tools: Vec<ExcludedRecoveryTool>,
            $(
                $(#[$be_meta])*
                pub $be_field: $be_ty,
            )*
            /// Versioned compute Price table applied to all cost views (`#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub price_table: Option<ComputePriceTable>,
            /// Structured 4-Level Benchmark Mapping (`Level 1`–`Level 4` 6D Pareto + Hypervolume; `#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub four_level: Option<FourLevelBenchmarkView>,
            /// Structured Benchmark Nutrition Label (`#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub nutrition_label: Option<BenchmarkNutritionLabel>,
            /// Compact ACM reproducibility summary referencing `reproducibility-bundle.json` (`#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub reproducibility_bundle: Option<AcmReproducibilitySummary>,
            /// Mandatory prominent `Crawl4AI` attribution whenever `crawl4ai` trials appear (`#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub crawl4ai_attribution: Option<Crawl4AiAttribution>,
        }
    };
}

define_published_report_struct! {
    /// Top-level `summary.json` written to `bench/results/<id>/`.
    pub struct PublishedSummary {
        after_commit {
            /// Publication folder name under `bench/results/` (`<version>` or `<date>-<short_commit>`).
            pub folder_name: String,
        }
        after_redo {
            /// Proving ground seed recorded for standalone reproduction (`story:2-26`).
            pub proving_ground_seed: u64,
        }
        after_standings {
            /// Declared claims.
            pub claims: Vec<PublishedClaim>,
        }
        before_enrichment {
            /// Relative path to the comparison Markdown report from repo root.
            pub compare_report_path: String,
            /// Relative path to `release-assets.json` from repo root.
            pub release_assets_path: String,
            /// Relative path to `nutrition-label.json` from repo root (`#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub nutrition_label_path: Option<String>,
            /// Relative path to `reproducibility-bundle.json` from repo root (`#4674`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub reproducibility_bundle_path: Option<String>,
        }
    }
}

define_published_report_struct! {
    /// Published comparison report JSON (`bench/results/<id>/compare/report.json`).
    pub struct PublishedCompareReport {
        after_commit {}
        after_redo {}
        after_standings {}
        before_enrichment {
            /// Digest-linked release assets (raw data, redacted traces, Callgrind outputs).
            pub release_assets: Vec<ReleaseAssetEntry>,
        }
    }
}

/// Redacted trial record entry committed in `compare/trials.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublishedTrialSummary {
    /// Active trial count in the raw run.
    pub total_active_trials: usize,
    /// Trials included verbatim (first-party + non-held competitors).
    pub published_trials: Vec<Layer3TrialRecord>,
    /// Count of trials withheld per held competitor arm (row named, figures withheld).
    pub held_competitors: BTreeMap<String, String>,
}

/// Request parameters for [`super::publish_run`] and [`super::publish_run_with_git`].
///
/// Intentionally carries NO cell-selection or competitor-filtering option:
/// every published run is written whole (`#2452`, ADR 0025).
#[derive(Clone, Debug)]
pub struct PublishRequest {
    /// Directory containing the benchmark/comparison run (`report.json`, `trials.ndjson`, etc.).
    pub run_dir: PathBuf,
    /// Repository root where `bench/results/`, `bench/review-windows.toml`, and `docs/root/benchmarks.md` live.
    pub repo_root: PathBuf,
    /// Target minor/major release version (`x.y.0`, including `0.y.0` previews).
    pub version: Option<String>,
    /// Target commit SHA for an owner-requested inter-version run on public `main`.
    pub commit: Option<String>,
    /// Optional publication date override (`YYYY-MM-DD`; defaults to today UTC).
    pub publish_date: Option<IsoDate>,
    /// Optional GitHub Release tag for digest-linked release asset URLs.
    pub release_tag: Option<String>,
    /// Optional staging directory for redacted release assets (defaults to `<repo_root>/target/bench-release-assets/<folder>`).
    pub assets_out_dir: Option<PathBuf>,
    /// Optional link to the harness-correction commit or PR when the run commit differs only in harness files.
    pub correction_link: Option<String>,
    /// Minimum required paired blocks per matrix cell (defaults to [`MIN_EXPLORATORY_BLOCKS`]).
    pub min_blocks: usize,
    /// Optional cross-check against the recorded Proving ground seed (`story:2-26`).
    pub proving_ground_seed: Option<u64>,
    /// Optional explicit calibration. It must agree with `<run_dir>/calibration.toml`
    /// when present. Without either file, use the repository or built-in config.
    pub calibration_config: Option<PathBuf>,
    /// Optional external copy of the predeclared [`ClaimsManifest`]. Must match `trials.claims.json`.
    pub claims_manifest: Option<ClaimsManifest>,
    /// Optional independently preserved plan. All copies must match `trials.claims.json`.
    pub claims_manifest_path: Option<PathBuf>,
    /// Optional explicit path to a versioned compute `price-table.toml` (`#4674`).
    pub price_table_path: Option<PathBuf>,
    /// Level 4 multi-objective scoring policy (`Pareto6dHypervolume`; linear weights rejected fail-closed; `#4674`).
    pub pareto_scoring_policy: ParetoScoringPolicy,
}

const fn default_warm_lifecycle() -> LifecycleKind {
    LifecycleKind::Warm
}

impl PublishRequest {
    /// Creates a request with standard defaults (`min_blocks = 5`, default seed `4144`).
    #[must_use]
    pub fn new(run_dir: PathBuf, repo_root: PathBuf) -> Self {
        Self {
            run_dir,
            repo_root,
            version: None,
            commit: None,
            publish_date: None,
            release_tag: None,
            assets_out_dir: None,
            correction_link: None,
            min_blocks: MIN_EXPLORATORY_BLOCKS,
            proving_ground_seed: None,
            calibration_config: None,
            claims_manifest: None,
            claims_manifest_path: None,
            price_table_path: None,
            pareto_scoring_policy: ParetoScoringPolicy::Pareto6dHypervolume,
        }
    }
}

/// Paths and metadata produced by a successful publication.
#[derive(Clone, Debug)]
pub struct PublishOutcome {
    /// Published result directory (`bench/results/<version>` or `bench/results/<date>-<commit>`).
    pub result_dir: PathBuf,
    /// Comparison report directory (`<result_dir>/compare`).
    pub compare_dir: PathBuf,
    /// Regenerated Benchmarks docs page (`docs/root/benchmarks.md`).
    pub benchmarks_doc_path: PathBuf,
    /// Staging directory holding redacted release assets ready to attach to the GitHub Release.
    pub assets_staging_dir: PathBuf,
    /// Summary written to `<result_dir>/summary.json`.
    pub summary: PublishedSummary,
    /// Release asset manifest written to `<result_dir>/release-assets.json`.
    pub release_assets: ReleaseAssetManifest,
    /// Benchmark Nutrition Label written to `<result_dir>/nutrition-label.json` (`#4674`).
    pub nutrition_label: BenchmarkNutritionLabel,
    /// Self-contained ACM reproducibility bundle written to `<result_dir>/reproducibility-bundle.json` (`#4674`).
    pub reproducibility_bundle: AcmReproducibilityBundle,
}
