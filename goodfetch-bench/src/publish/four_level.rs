//! 4-Level Benchmark Mapping taxonomy and structured report grouping
//! (ADR 0025, Spec #4667, ticket #4674).
//!
//! Organizes every published cell derived from raw `trials.ndjson` into:
//! - **Level 1 (Atomic Component):** isolated pure-component / Layer 1 brick comparisons.
//! - **Level 2 (Capability / Feature Cell):** split into **Self-Ablation** (`+1` toggle inside
//!   Goodfetch) and **Cross-Tool Feature Parity** (single-capability cells across rivals).
//! - **Level 3 (End-to-End Job-to-be-Done):** full workflows grouped explicitly by symmetric
//!   `Default` and `Matched` guarantee axes.
//! - **Level 4 (Multi-Objective 6D Pareto Frontier):** 6D Pareto dominance gated by the hard
//!   `>= 95%` verified validity floor + deterministic Hypervolume indicator.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::pareto::Level4ParetoScope;
use super::{PublishedCellRow, is_first_party_arm};
use crate::competitor::{CompileAxis, GuaranteeAxis};

/// Schema version for structured 4-Level Benchmark Mapping views.
pub const FOUR_LEVEL_SCHEMA_VERSION: &str = "goodfetch-bench.four-level.v1";

/// Classification of one benchmark cell within the 4-Level Benchmark Mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkMappingLevel {
    /// Level 1: Atomic Component / single-layer brick.
    Level1AtomicComponent,
    /// Level 2a: Capability / Feature Cell — Self-Ablation (`+1` toggle).
    Level2SelfAblation,
    /// Level 2b: Capability / Feature Cell — Cross-Tool Feature Parity.
    Level2CrossToolFeatureParity,
    /// Level 3: End-to-End Job-to-be-Done (`Default` and `Matched` axes).
    Level3EndToEndJob,
}

impl BenchmarkMappingLevel {
    /// Stable `snake_case` label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Level1AtomicComponent => "level1_atomic_component",
            Self::Level2SelfAblation => "level2_self_ablation",
            Self::Level2CrossToolFeatureParity => "level2_cross_tool_feature_parity",
            Self::Level3EndToEndJob => "level3_end_to_end_job",
        }
    }
}

/// Level 2 Capability / Feature Cell split into Self-Ablation and Cross-Tool Feature Parity.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Level2CapabilityView {
    /// Level 2a: Goodfetch `+1` toggle / self-ablation rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_ablation: Vec<PublishedCellRow>,
    /// Level 2b: Cross-tool single-capability parity rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_tool_feature_parity: Vec<PublishedCellRow>,
}

/// Coverage symmetry across `Default` and `Matched` guarantee axes for a Level 3 job cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxisSymmetry {
    /// Both `Default` and `Matched` guarantee axes are present for this job scope.
    Symmetric,
    /// Only `Default` guarantee axis rows are present for this job scope.
    DefaultOnly,
    /// Only `Matched` guarantee axis rows are present for this job scope.
    MatchedOnly,
}

impl AxisSymmetry {
    /// Stable `snake_case` label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Symmetric => "symmetric",
            Self::DefaultOnly => "default_only",
            Self::MatchedOnly => "matched_only",
        }
    }
}

/// Per-job axis coverage summary verifying symmetric `Default` and `Matched` reporting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level3JobAxisSummary {
    /// Job family / workload name (for example `raw`, `polite`, `extraction`, `w8-antibot`).
    pub family: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    pub host_hard_hash: String,
    /// Deterministic workload digest.
    pub workload_digest: String,
    /// Declared workload size (when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_size: Option<u64>,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Active concurrency.
    pub concurrency: u32,
    /// Arms evaluated on the `Default` guarantee axis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_arms: Vec<String>,
    /// Arms evaluated on the `Matched` guarantee axis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_arms: Vec<String>,
    /// Whether both `Default` and `Matched` axes are symmetrically represented.
    pub symmetry: AxisSymmetry,
}

/// Level 3 End-to-End Job-to-be-Done view organized on symmetric `Default` and `Matched` axes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Level3EndToEndView {
    /// All Level 3 rows measured on the `Default` guarantee axis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_axis: Vec<PublishedCellRow>,
    /// All Level 3 rows measured on the `Matched` guarantee axis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_axis: Vec<PublishedCellRow>,
    /// Per-job symmetry audit summarizing `Default` vs `Matched` arm coverage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_axes_summary: Vec<Level3JobAxisSummary>,
}

/// Complete 4-Level Benchmark Mapping structure emitted by `goodfetch-bench publish`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FourLevelBenchmarkView {
    /// Schema version (`goodfetch-bench.four-level.v1`).
    pub schema_version: String,
    /// Level 1: Atomic Component rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub level1_atomic_components: Vec<PublishedCellRow>,
    /// Level 2: Capability / Feature Cells (`Self-Ablation` + `Cross-Tool Feature Parity`).
    pub level2_capability_cells: Level2CapabilityView,
    /// Level 3: End-to-End Job-to-be-Done rows grouped by symmetric `Default` and `Matched` axes.
    pub level3_end_to_end_jobs: Level3EndToEndView,
    /// Level 4: 6D Pareto frontier & exact deterministic Hypervolume scopes (`>= 95%` floor).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub level4_pareto_6d: Vec<Level4ParetoScope>,
}

/// Classifies a single published cell into Level 1, Level 2a (Self-Ablation),
/// Level 2b (Cross-Tool Feature Parity), or Level 3 (End-to-End Job-to-be-Done).
#[must_use]
pub fn classify_cell_level(cell: &PublishedCellRow) -> BenchmarkMappingLevel {
    let family = cell.family.trim().to_ascii_lowercase();
    let profile = cell
        .settings_profile
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let arm = cell.arm.trim().to_ascii_lowercase();

    // Level 1: Atomic Component / Layer 1 bricks.
    if is_level1_family(&family)
        || profile.starts_with("level1")
        || profile.starts_with("l1:")
        || profile.starts_with("l1-")
    {
        return BenchmarkMappingLevel::Level1AtomicComponent;
    }

    // Level 2a: Self-Ablation (`+1` feature toggle inside Goodfetch).
    if family.starts_with("ablation:")
        || family.starts_with("self-ablation:")
        || family.starts_with("l2-ablation:")
        || family == "ablation"
        || family == "self-ablation"
        || profile.starts_with("ablation")
        || profile.starts_with("self-ablation")
        || profile.starts_with("toggle:")
    {
        return BenchmarkMappingLevel::Level2SelfAblation;
    }

    // Level 2b: Cross-Tool Feature Parity cell.
    if family.starts_with("feature:")
        || family.starts_with("f-")
        || family.starts_with("l2-feature:")
        || family.starts_with("capability:")
        || family.starts_with("parity:")
        || profile.starts_with("feature:")
        || profile.starts_with("l2-parity:")
    {
        return BenchmarkMappingLevel::Level2CrossToolFeatureParity;
    }

    // First-party dedicated toggle arms (e.g. `collie-guard-off` when no external rival
    // is being compared directly in a Level 3 job, handled cleanly below if paired).
    if is_first_party_arm(&arm) && arm.contains("-ablation") {
        return BenchmarkMappingLevel::Level2SelfAblation;
    }

    // Default: Level 3 End-to-End Job-to-be-Done.
    BenchmarkMappingLevel::Level3EndToEndJob
}

fn is_level1_family(family_lower: &str) -> bool {
    matches!(
        family_lower,
        "http-fetch"
            | "parse-extract"
            | "politeness"
            | "frontier"
            | "storage-sqlite"
            | "browser-cdp"
            | "ipc-runtime"
            | "memory"
            | "synthetic"
            | "html"
            | "tls-fetch"
            | "cdp-rtt"
            | "engine-swap"
    ) || family_lower.starts_with("l1:")
        || family_lower.starts_with("level1:")
        || family_lower.starts_with("brick:")
        || family_lower.starts_with("component:")
}

/// Builds the complete [`FourLevelBenchmarkView`] from published cells and Level 4
/// 6D Pareto scopes derived from raw `trials.ndjson`.
#[must_use]
pub(crate) fn build_four_level_view(
    cells: &[PublishedCellRow],
    level4_pareto_6d: Vec<Level4ParetoScope>,
) -> FourLevelBenchmarkView {
    type JobKey<'a> = (&'a str, &'a str, &'a str, Option<u64>, CompileAxis, u32);

    let mut level1 = Vec::new();
    let mut level2_self_ablation = Vec::new();
    let mut level2_parity = Vec::new();
    let mut level3_default = Vec::new();
    let mut level3_matched = Vec::new();

    // Track first-party toggle arms (such as `collie-guard-off`) that also belong in
    // Level 2 Self-Ablation when their base first-party arm (`collie`) is present in the run.
    let first_party_arms_present: BTreeSet<String> = cells
        .iter()
        .filter(|c| is_first_party_arm(&c.arm))
        .map(|c| c.arm.to_ascii_lowercase())
        .collect();
    let has_collie_guard_ablation = first_party_arms_present.contains("collie")
        && first_party_arms_present.contains("collie-guard-off");

    let mut job_axes: BTreeMap<JobKey<'_>, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();

    for cell in cells {
        match classify_cell_level(cell) {
            BenchmarkMappingLevel::Level1AtomicComponent => level1.push(cell.clone()),
            BenchmarkMappingLevel::Level2SelfAblation => level2_self_ablation.push(cell.clone()),
            BenchmarkMappingLevel::Level2CrossToolFeatureParity => {
                level2_parity.push(cell.clone());
            }
            BenchmarkMappingLevel::Level3EndToEndJob => {
                let arm_lower = cell.arm.to_ascii_lowercase();
                if has_collie_guard_ablation
                    && (arm_lower == "collie" || arm_lower == "collie-guard-off")
                    && (cell.family == "browser" || cell.family == "collie")
                {
                    level2_self_ablation.push(cell.clone());
                }
                let key: JobKey<'_> = (
                    cell.family.as_str(),
                    cell.host_hard_hash.as_str(),
                    cell.workload_digest.as_str(),
                    cell.workload_size,
                    cell.compile_axis,
                    cell.concurrency,
                );
                let entry = job_axes.entry(key).or_default();
                match cell.guarantee_axis {
                    GuaranteeAxis::Default => {
                        entry.0.insert(cell.arm.clone());
                        level3_default.push(cell.clone());
                    }
                    GuaranteeAxis::Matched => {
                        entry.1.insert(cell.arm.clone());
                        level3_matched.push(cell.clone());
                    }
                }
            }
        }
    }

    let job_axes_summary: Vec<Level3JobAxisSummary> = job_axes
        .into_iter()
        .map(
            |(
                (family, host_hard_hash, workload_digest, workload_size, compile_axis, concurrency),
                (default_set, matched_set),
            )| {
                let symmetry = match (!default_set.is_empty(), !matched_set.is_empty()) {
                    (true, true) => AxisSymmetry::Symmetric,
                    (true, false) => AxisSymmetry::DefaultOnly,
                    (false, true | false) => AxisSymmetry::MatchedOnly,
                };
                Level3JobAxisSummary {
                    family: family.to_owned(),
                    host_hard_hash: host_hard_hash.to_owned(),
                    workload_digest: workload_digest.to_owned(),
                    workload_size,
                    compile_axis,
                    concurrency,
                    default_arms: default_set.into_iter().collect(),
                    matched_arms: matched_set.into_iter().collect(),
                    symmetry,
                }
            },
        )
        .collect();

    FourLevelBenchmarkView {
        schema_version: FOUR_LEVEL_SCHEMA_VERSION.to_owned(),
        level1_atomic_components: level1,
        level2_capability_cells: Level2CapabilityView {
            self_ablation: level2_self_ablation,
            cross_tool_feature_parity: level2_parity,
        },
        level3_end_to_end_jobs: Level3EndToEndView {
            default_axis: level3_default,
            matched_axis: level3_matched,
            job_axes_summary,
        },
        level4_pareto_6d,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::competitor::LifecycleKind;
    use crate::publish::HoldStatus;

    fn stub_cell(
        family: &str,
        arm: &str,
        guarantee_axis: GuaranteeAxis,
        settings_profile: Option<&str>,
    ) -> PublishedCellRow {
        PublishedCellRow {
            campaign: "c".to_owned(),
            host_hard_hash: "sha256:host".to_owned(),
            family: family.to_owned(),
            product: arm.to_owned(),
            lifecycle: LifecycleKind::Warm,
            workload_digest: format!("sha256:{family}"),
            workload_size: Some(100),
            compile_axis: CompileAxis::Peak,
            guarantee_axis,
            settings_profile: settings_profile.map(str::to_owned),
            allocator: None,
            concurrency: 16,
            arm: arm.to_owned(),
            hold_status: HoldStatus::Published,
            hold_label: "published".to_owned(),
            views: None,
            completion_ci95: None,
        }
    }

    #[test]
    fn groups_cells_into_all_four_levels_with_symmetric_level3_axes() {
        let cells = vec![
            stub_cell("parse-extract", "foxhound", GuaranteeAxis::Matched, None),
            stub_cell("ablation:adblock", "foxhound", GuaranteeAxis::Default, None),
            stub_cell("f-extract", "crawl4ai", GuaranteeAxis::Matched, None),
            stub_cell("raw", "foxhound", GuaranteeAxis::Default, None),
            stub_cell("raw", "foxhound", GuaranteeAxis::Matched, None),
            stub_cell("raw", "spider", GuaranteeAxis::Default, None),
            stub_cell("raw", "spider", GuaranteeAxis::Matched, None),
        ];

        let view = build_four_level_view(&cells, Vec::new());
        assert_eq!(view.schema_version, FOUR_LEVEL_SCHEMA_VERSION);
        assert_eq!(view.level1_atomic_components.len(), 1);
        assert_eq!(view.level1_atomic_components[0].family, "parse-extract");
        assert_eq!(view.level2_capability_cells.self_ablation.len(), 1);
        assert_eq!(
            view.level2_capability_cells.self_ablation[0].family,
            "ablation:adblock"
        );
        assert_eq!(
            view.level2_capability_cells.cross_tool_feature_parity.len(),
            1
        );
        assert_eq!(
            view.level2_capability_cells.cross_tool_feature_parity[0].family,
            "f-extract"
        );
        assert_eq!(view.level3_end_to_end_jobs.default_axis.len(), 2);
        assert_eq!(view.level3_end_to_end_jobs.matched_axis.len(), 2);
        assert_eq!(view.level3_end_to_end_jobs.job_axes_summary.len(), 1);
        assert_eq!(
            view.level3_end_to_end_jobs.job_axes_summary[0].symmetry,
            AxisSymmetry::Symmetric
        );
    }
}
