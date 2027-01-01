//! Level 4 six-dimensional Pareto frontier and exact deterministic Hypervolume
//! indicator (ADR 0025, Spec #4667, ticket #4674).
//!
//! Enforces a hard `>= 95%` verified validity feasibility floor so fast-failing
//! or partial-fidelity arms can never dominate valid engines, computes exact
//! deterministic 6D Hypervolume (`HV`) via Hypervolume by Slicing Objectives
//! (HSO) with canonical tie-breaking, and explicitly rejects linear weighted
//! composite scoring.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::conclusions::{complete_compute_cost, complete_peak_pss, ranked_in_scope};
use super::{
    CellEligibilityKey, ConclusionScopeKey, DependentConclusionStatus, HoldStatus,
    ParetoFrontierConclusion, PublishError, arm_variant_label, is_recovery_excluded,
};
use crate::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::types::{ExcludedRecoveryTool, Metric, NetworkLatencyProfile};
use crate::views::{COMPLETION_FEASIBILITY_FLOOR, CellThreePlusOneViews, FeasibilityStatus};

/// Canonical scoring policy for Level 4 multi-objective evaluation.
///
/// Linear weighted composite scoring is explicitly rejected fail-closed because
/// weighted sums cannot recover Pareto-optimal points in non-convex frontier
/// regions (ADR 0025, Spec #4667, #4674).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParetoScoringPolicy {
    /// Hard `>= 95%` feasibility floor + exact 6D Pareto dominance + deterministic Hypervolume.
    #[default]
    Pareto6dHypervolume,
    /// Linear weighted composite scalarization — forbidden and rejected fail-closed.
    LinearWeightedComposite,
}

impl ParetoScoringPolicy {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pareto6dHypervolume => "pareto_6d_hypervolume",
            Self::LinearWeightedComposite => "linear_weighted_composite",
        }
    }
}

/// Rejects linear weighted composite scoring fail-closed.
///
/// # Errors
///
/// Returns [`PublishError::LinearWeightedScoringRejected`] when
/// [`ParetoScoringPolicy::LinearWeightedComposite`] is requested.
pub fn validate_pareto_scoring_policy(policy: ParetoScoringPolicy) -> Result<(), PublishError> {
    match policy {
        ParetoScoringPolicy::Pareto6dHypervolume => Ok(()),
        ParetoScoringPolicy::LinearWeightedComposite => {
            Err(PublishError::LinearWeightedScoringRejected)
        }
    }
}

/// Raw six-dimensional objective measurements for one feasible arm in a cell.
///
/// Optimization directions:
/// 1. `verified_goodput` (`↑`, verified results / sec)
/// 2. `quality_score` (`↑`, `[0, 1]`: verified completion rate, scaled by `mean_extraction_f1` when measured)
/// 3. `stealth_score` (`↑`, `[0, 1]`, measured on anti-bot / access cells, `None` when not applicable)
/// 4. `peak_sum_pss_bytes` (`↓`, simultaneous process-tree `sum(PSS)` bytes)
/// 5. `compute_cost_usd_per_1k` (`↓`, normalized compute density `$/1,000 verified` from versioned Price table)
/// 6. `tail_latency_p99_ms` (`↓`, observed merged histogram `p99` in ms)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pareto6dObjectives {
    /// `[1]` Verified throughput (`verified_results / true_window_seconds`, higher is better).
    pub verified_goodput: f64,
    /// `[2]` Quality / verified validity score in `[0.0, 1.0]` (higher is better).
    pub quality_score: f64,
    /// `[3]` Controlled anti-bot / access pass rate in `[0.0, 1.0]` when applicable (higher is better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stealth_score: Option<f64>,
    /// `[4]` Simultaneous process-tree `sum(PSS)` peak in bytes (lower is better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_sum_pss_bytes: Option<u64>,
    /// `[5]` Normalized compute cost in USD per 1,000 verified results (lower is better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_cost_usd_per_1k: Option<f64>,
    /// `[6]` Tail latency (measured `p99` in ms, lower is better).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_latency_p99_ms: Option<f64>,
}

/// Deterministic reference box (`ideal` and `nadir` bounds) used to normalize
/// feasible 6D vectors into `[0, 1]^6` prior to exact Hypervolume computation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pareto6dReferenceBox {
    /// Ideal verified goodput upper bound (`max_i goodput_i`, `> 0`).
    pub ideal_goodput: f64,
    /// Nadir reference goodput (`0.0`).
    pub nadir_goodput: f64,
    /// Ideal quality upper bound (`1.0`).
    pub ideal_quality: f64,
    /// Nadir reference quality (`0.0`).
    pub nadir_quality: f64,
    /// Whether the stealth/access dimension was active in this scope.
    pub stealth_active: bool,
    /// Nadir reference `sum(PSS)` in bytes (`1.1 * max_i pss_i`, `None` when PSS is inapplicable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nadir_pss_bytes: Option<f64>,
    /// Nadir reference compute cost `$/1k verified` (`1.1 * max_i cost_i`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nadir_cost_usd_per_1k: Option<f64>,
    /// Nadir reference tail latency in ms (`1.1 * max_i p99_i`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nadir_tail_latency_ms: Option<f64>,
}

/// One feasible arm evaluated in a Level 4 6D Pareto scope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pareto6dArmEntry {
    /// Canonical arm label (including `[allocator]` suffix when declared).
    pub arm_label: String,
    /// Base arm identifier.
    pub arm: String,
    /// Optional allocator label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocator: Option<String>,
    /// Verified completion rate (`blocks_completed / blocks_total`, always `>= 0.95` here).
    pub completion_rate: f64,
    /// Raw 6D objective vector.
    pub objectives: Pareto6dObjectives,
    /// Normalized 6D maximization coordinates in `[0.0, 1.0]^6` relative to the scope reference box.
    pub normalized_point: [f64; 6],
    /// `true` iff no other feasible arm in the scope Pareto-dominates this arm.
    pub on_frontier: bool,
    /// Exclusive Hypervolume contribution `HV(F) - HV(F \ {arm})` (`0.0` for dominated arms).
    pub exclusive_hypervolume: f64,
}

/// One excluded / infeasible arm recorded explicitly beside the frontier so
/// fast-failing or partial-fidelity engines stay visible without dominating valid arms.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfeasibleArmNote {
    /// Canonical arm label (including `[allocator]` suffix when declared).
    pub arm_label: String,
    /// Explicit machine-readable exclusion reason(s).
    pub reasons: Vec<String>,
}

/// One canonical 2D projection of the 6D Pareto frontier for chart rendering.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pareto2dProjection {
    /// Projection identifier (`goodput_vs_cost`, `goodput_vs_memory`, `quality_vs_tail_latency`).
    pub name: String,
    /// X-axis label and direction.
    pub x_axis: String,
    /// Y-axis label and direction.
    pub y_axis: String,
    /// Feasible points `(arm_label, x, y, on_6d_frontier)` sorted canonically.
    pub points: Vec<Pareto2dPoint>,
}

/// One plotted arm coordinate in a canonical 2D projection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pareto2dPoint {
    /// Canonical arm label.
    pub arm_label: String,
    /// X coordinate value.
    pub x: f64,
    /// Y coordinate value.
    pub y: f64,
    /// Whether this arm lies on the full 6D Pareto frontier.
    pub on_6d_frontier: bool,
}

/// Complete Level 4 6D Pareto frontier and Hypervolume evaluation for one full
/// benchmark scope (`family`, `host_hard_hash`, `lifecycle`, `workload_digest`,
/// `workload_size`, `compile_axis`, `guarantee_axis`, `settings_profile`,
/// `concurrency`, `network_profile`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Level4ParetoScope {
    /// Family / scenario name.
    pub family: String,
    /// Deterministic `HostIdentityHard` SHA-256 fingerprint.
    pub host_hard_hash: String,
    /// Symmetric adapter lifecycle (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Deterministic workload configuration digest.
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
    pub network_profile: NetworkLatencyProfile,
    /// Hard verified validity feasibility floor (`0.95`).
    pub feasibility_floor: f64,
    /// Enforced multi-objective scoring policy (always `pareto_6d_hypervolume`).
    pub scoring_policy: ParetoScoringPolicy,
    /// Publication status, including holds, incomplete telemetry and missing prices.
    pub status: DependentConclusionStatus,
    /// Exact normalized 6D Hypervolume indicator in `[0.0, 1.0]` (`None` when deferred or unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypervolume: Option<f64>,
    /// Reference box used to compute `hypervolume` (`None` when deferred or unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_box: Option<Pareto6dReferenceBox>,
    /// Non-dominated feasible arm labels on the 6D Pareto frontier (`empty` when deferred or unavailable).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontier_arms: Vec<String>,
    /// All feasible arms evaluated with their 6D vectors and exclusive Hypervolume contributions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feasible_arms: Vec<Pareto6dArmEntry>,
    /// Arms excluded for falling below the `>= 95%` validity floor, missing telemetry, or correctness failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub infeasible_arms: Vec<InfeasibleArmNote>,
    /// Three canonical 2D projections (`goodput_vs_cost`, `goodput_vs_memory`, `quality_vs_tail_latency`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canonical_projections: Vec<Pareto2dProjection>,
}

impl Level4ParetoScope {
    /// Projects this Level 4 6D Pareto evaluation onto the legacy
    /// [`ParetoFrontierConclusion`] summary record (single canonical source).
    #[must_use]
    pub fn to_conclusion(&self) -> ParetoFrontierConclusion {
        ParetoFrontierConclusion {
            family: self.family.clone(),
            host_hard_hash: self.host_hard_hash.clone(),
            lifecycle: self.lifecycle,
            workload_digest: self.workload_digest.clone(),
            workload_size: self.workload_size,
            compile_axis: self.compile_axis,
            guarantee_axis: self.guarantee_axis,
            settings_profile: self.settings_profile.clone(),
            concurrency: self.concurrency,
            network_profile: self.network_profile,
            status: self.status.clone(),
            frontier_arms: self.frontier_arms.clone(),
            infeasible_arms: self
                .infeasible_arms
                .iter()
                .map(|note| note.arm_label.clone())
                .collect(),
        }
    }
}

/// Returns `true` iff `a` Pareto-dominates `b` across all 6 objectives:
/// `a` is at least as good as `b` in every active dimension and strictly better
/// in at least one active dimension.
#[must_use]
pub fn pareto_6d_dominates(a: &Pareto6dObjectives, b: &Pareto6dObjectives) -> bool {
    const EPS: f64 = 1e-12;
    if a.tail_latency_p99_ms.is_none()
        || b.tail_latency_p99_ms.is_none()
        || !a.verified_goodput.is_finite()
        || !b.verified_goodput.is_finite()
        || !a.quality_score.is_finite()
        || !b.quality_score.is_finite()
    {
        return false;
    }

    let mut strictly_better = false;

    // [1] Verified Goodput (higher is better)
    if a.verified_goodput + EPS < b.verified_goodput {
        return false;
    }
    if a.verified_goodput > b.verified_goodput + EPS {
        strictly_better = true;
    }

    // [2] Quality / Verified Validity (higher is better)
    if a.quality_score + EPS < b.quality_score {
        return false;
    }
    if a.quality_score > b.quality_score + EPS {
        strictly_better = true;
    }

    // [3] Controlled Stealth / Access pass rate (higher is better)
    match (a.stealth_score, b.stealth_score) {
        (Some(sa), Some(sb)) => {
            if sa + EPS < sb {
                return false;
            }
            if sa > sb + EPS {
                strictly_better = true;
            }
        }
        (None, Some(_)) => return false,
        _ => {}
    }

    // [4] Simultaneous Tree sum(PSS) bytes (lower is better)
    match (a.peak_sum_pss_bytes, b.peak_sum_pss_bytes) {
        (Some(pa), Some(pb)) => {
            if pa > pb {
                return false;
            }
            if pa < pb {
                strictly_better = true;
            }
        }
        (None, Some(_)) => return false,
        _ => {}
    }

    // [5] Compute cost $/1k verified (lower is better)
    match (a.compute_cost_usd_per_1k, b.compute_cost_usd_per_1k) {
        (Some(ca), Some(cb)) => {
            if ca > cb + EPS {
                return false;
            }
            if ca + EPS < cb {
                strictly_better = true;
            }
        }
        (None, Some(_)) => return false,
        _ => {}
    }

    // [6] Tail latency p99 ms (lower is better)
    match (a.tail_latency_p99_ms, b.tail_latency_p99_ms) {
        (Some(la), Some(lb)) => {
            if la > lb + EPS {
                return false;
            }
            if la + EPS < lb {
                strictly_better = true;
            }
        }
        (None, Some(_)) => return false,
        _ => {}
    }

    strictly_better
}

/// Computes the exact Lebesgue hypervolume of `union_i [0, p_i[0]] x ... x [0, p_i[5]]`
/// in `[0, 1]^6` using deterministic Hypervolume by Slicing Objectives (HSO)
/// with non-dominated filtering at every dimension slice.
///
/// Order-invariant: input order does not affect the exact result.
#[must_use]
pub fn compute_exact_hypervolume_6d(points: &[[f64; 6]]) -> f64 {
    let cleaned: Vec<[f64; 6]> = points
        .iter()
        .copied()
        .filter(|p| p.iter().all(|v| v.is_finite() && *v > 0.0))
        .map(|p| {
            [
                p[0].clamp(0.0, 1.0),
                p[1].clamp(0.0, 1.0),
                p[2].clamp(0.0, 1.0),
                p[3].clamp(0.0, 1.0),
                p[4].clamp(0.0, 1.0),
                p[5].clamp(0.0, 1.0),
            ]
        })
        .collect();
    if cleaned.is_empty() {
        return 0.0;
    }
    let slice_vecs: Vec<Vec<f64>> = cleaned.into_iter().map(|p| p.to_vec()).collect();
    let nondominated = prune_dominated_max(&slice_vecs);
    hypervolume_recursive(&nondominated, 6)
}

fn dominates_max(a: &[f64], b: &[f64]) -> bool {
    let mut strict = false;
    for (&x, &y) in a.iter().zip(b.iter()) {
        if x < y {
            return false;
        }
        if x > y {
            strict = true;
        }
    }
    strict
}

fn prune_dominated_max(points: &[Vec<f64>]) -> Vec<Vec<f64>> {
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| {
        for (x, y) in a.iter().zip(b.iter()) {
            let ord = y.total_cmp(x);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    sorted.dedup();
    let mut out: Vec<Vec<f64>> = Vec::with_capacity(sorted.len());
    for candidate in sorted {
        let is_dominated = out.iter().any(|kept| dominates_max(kept, &candidate));
        if !is_dominated {
            out.push(candidate);
        }
    }
    out
}

fn hypervolume_recursive(points: &[Vec<f64>], dim: usize) -> f64 {
    if points.is_empty() || dim == 0 {
        return 0.0;
    }
    if points.len() == 1 {
        return points[0][..dim].iter().product();
    }
    if dim == 1 {
        return points.iter().map(|p| p[0]).fold(0.0_f64, f64::max);
    }
    if dim == 2 {
        let mut pairs: Vec<(f64, f64)> = points.iter().map(|p| (p[0], p[1])).collect();
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)));
        let mut area = 0.0_f64;
        let mut max_y = 0.0_f64;
        for (idx, &(x, y)) in pairs.iter().enumerate() {
            if y > max_y {
                max_y = y;
            }
            let next_x = pairs.get(idx + 1).map_or(0.0, |p| p.0);
            let width = x - next_x;
            if width > 0.0 {
                area += width * max_y;
            }
        }
        return area;
    }

    let axis = dim - 1;
    let mut ordered = points.to_vec();
    ordered.sort_by(|a, b| {
        b[axis].total_cmp(&a[axis]).then_with(|| {
            for (x, y) in a[..axis].iter().zip(b[..axis].iter()) {
                let ord = y.total_cmp(x);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        })
    });

    let mut total_vol = 0.0_f64;
    let mut active_proj: Vec<Vec<f64>> = Vec::with_capacity(ordered.len());
    let mut idx = 0;
    while idx < ordered.len() {
        let z = ordered[idx][axis];
        while idx < ordered.len() && ordered[idx][axis].to_bits() == z.to_bits() {
            active_proj.push(ordered[idx][..axis].to_vec());
            idx += 1;
        }
        let next_z = ordered.get(idx).map_or(0.0, |p| p[axis]);
        let height = z - next_z;
        if height > 0.0 {
            let pruned = prune_dominated_max(&active_proj);
            total_vol += height * hypervolume_recursive(&pruned, axis);
            active_proj = pruned;
        }
    }
    total_vol
}

struct FeasibleArm<'a> {
    view: &'a CellThreePlusOneViews,
    completion_rate: f64,
    objectives: Pareto6dObjectives,
}

/// Keep the measured completion used to compute quality with its objectives.
fn extract_cell_objectives(cell: &CellThreePlusOneViews) -> Option<FeasibleArm<'_>> {
    let (completion_rate, verified_goodput) = cell.verified_rates()?;
    let completion = completion_rate.clamp(0.0, 1.0);
    let quality_score = match cell.mean_extraction_f1 {
        Some(f1) if f1.is_finite() => f1.clamp(0.0, 1.0) * completion,
        _ => completion,
    };
    let stealth_score = if let Some(w8) = &cell.antibot_w8 {
        w8.factual_verification_rate
            .filter(|r| r.is_finite())
            .map(|r| r.clamp(0.0, 1.0))
    } else {
        is_stealth_family(&cell.family).then_some(completion)
    };
    let peak_sum_pss_bytes = complete_peak_pss(cell);
    let compute_cost_usd_per_1k = complete_compute_cost(cell);
    #[expect(
        clippy::cast_precision_loss,
        reason = "histogram nanosecond quantiles convert cleanly to f64 milliseconds"
    )]
    let tail_latency_p99_ms = cell
        .view1_raw
        .latency_quantiles
        .as_ref()
        .filter(|q| q.sample_count >= crate::open_loop::histogram::MIN_SAMPLES_FOR_P99)
        .and_then(|q| q.p99_ns)
        .map(|ns| ns as f64 / 1_000_000.0)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let objectives = Pareto6dObjectives {
        verified_goodput,
        quality_score,
        stealth_score,
        peak_sum_pss_bytes,
        compute_cost_usd_per_1k,
        tail_latency_p99_ms,
    };
    Some(FeasibleArm {
        view: cell,
        completion_rate,
        objectives,
    })
}

fn is_stealth_family(family: &str) -> bool {
    let lower = family.trim().to_ascii_lowercase();
    lower == "w8"
        || lower.starts_with("w8-")
        || lower.starts_with("w8_")
        || lower == "access"
        || lower == "antibot"
        || lower == "anti-bot"
        || lower == "f-stealth"
        || lower.contains("stealth")
}

#[expect(
    clippy::cast_precision_loss,
    reason = "memory byte counts fit cleanly within f64 normalization precision"
)]
fn build_reference_box(feasible: &[FeasibleArm<'_>]) -> Pareto6dReferenceBox {
    let ideal_goodput = feasible
        .iter()
        .map(|arm| arm.objectives.verified_goodput)
        .filter(|v| v.is_finite() && *v > 0.0)
        .fold(0.0_f64, f64::max)
        .max(1e-9);
    let stealth_active = feasible
        .iter()
        .any(|arm| arm.objectives.stealth_score.is_some());
    let max_pss = feasible
        .iter()
        .filter_map(|arm| arm.objectives.peak_sum_pss_bytes.map(|b| b as f64))
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        });
    let nadir_pss_bytes = max_pss.map(|m| if m > 0.0 { m * 1.1 } else { 1.0 });
    let max_cost = feasible
        .iter()
        .filter_map(|arm| arm.objectives.compute_cost_usd_per_1k)
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        });
    let nadir_cost_usd_per_1k = max_cost.map(|m| if m > 0.0 { m * 1.1 } else { 1.0 });
    let max_lat = feasible
        .iter()
        .filter_map(|arm| arm.objectives.tail_latency_p99_ms)
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        });
    let nadir_tail_latency_ms = max_lat.map(|m| if m > 0.0 { m * 1.1 } else { 1.0 });

    Pareto6dReferenceBox {
        ideal_goodput,
        nadir_goodput: 0.0,
        ideal_quality: 1.0,
        nadir_quality: 0.0,
        stealth_active,
        nadir_pss_bytes,
        nadir_cost_usd_per_1k,
        nadir_tail_latency_ms,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "memory byte counts fit cleanly within f64 normalization precision"
)]
fn normalize_objectives(o: &Pareto6dObjectives, box_ref: &Pareto6dReferenceBox) -> [f64; 6] {
    let u_goodput = (o.verified_goodput / box_ref.ideal_goodput).clamp(0.0, 1.0);
    let u_quality = o.quality_score.clamp(0.0, 1.0);
    let u_stealth = if box_ref.stealth_active {
        o.stealth_score.unwrap_or(0.0).clamp(0.0, 1.0)
    } else {
        // Neutral 1.0 factor so inactive dimensions multiply HV by 1.0 without distorting dominance.
        1.0
    };
    let u_pss = match (o.peak_sum_pss_bytes, box_ref.nadir_pss_bytes) {
        (Some(bytes), Some(nadir)) if nadir > 0.0 => (1.0 - (bytes as f64) / nadir).clamp(0.0, 1.0),
        (None, None) => 1.0,
        _ => 0.0,
    };
    let u_cost = match (o.compute_cost_usd_per_1k, box_ref.nadir_cost_usd_per_1k) {
        (Some(cost), Some(nadir)) if nadir > 0.0 => (1.0 - cost / nadir).clamp(0.0, 1.0),
        (None, None) => 1.0,
        _ => 0.0,
    };
    let u_latency = match (o.tail_latency_p99_ms, box_ref.nadir_tail_latency_ms) {
        (Some(lat), Some(nadir)) if nadir > 0.0 => (1.0 - lat / nadir).clamp(0.0, 1.0),
        (None, None) => 1.0,
        _ => 0.0,
    };
    [u_goodput, u_quality, u_stealth, u_pss, u_cost, u_latency]
}

fn build_canonical_projections(entries: &[Pareto6dArmEntry]) -> Vec<Pareto2dProjection> {
    let mut projections = Vec::with_capacity(3);

    let cost_pts: Vec<Pareto2dPoint> = entries
        .iter()
        .filter_map(|e| {
            e.objectives
                .compute_cost_usd_per_1k
                .map(|cost| Pareto2dPoint {
                    arm_label: e.arm_label.clone(),
                    x: e.objectives.verified_goodput,
                    y: cost,
                    on_6d_frontier: e.on_frontier,
                })
        })
        .collect();
    if !cost_pts.is_empty() {
        projections.push(Pareto2dProjection {
            name: "goodput_vs_cost".to_owned(),
            x_axis: "verified_goodput_per_sec (higher is better)".to_owned(),
            y_axis: "compute_cost_usd_per_1k_verified (lower is better)".to_owned(),
            points: cost_pts,
        });
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "MiB display coordinates fit cleanly within f64"
    )]
    let mem_pts: Vec<Pareto2dPoint> = entries
        .iter()
        .filter_map(|e| {
            e.objectives.peak_sum_pss_bytes.map(|pss| Pareto2dPoint {
                arm_label: e.arm_label.clone(),
                x: e.objectives.verified_goodput,
                y: pss as f64 / (1024.0 * 1024.0),
                on_6d_frontier: e.on_frontier,
            })
        })
        .collect();
    if !mem_pts.is_empty() {
        projections.push(Pareto2dProjection {
            name: "goodput_vs_memory".to_owned(),
            x_axis: "verified_goodput_per_sec (higher is better)".to_owned(),
            y_axis: "peak_sum_pss_mib (lower is better)".to_owned(),
            points: mem_pts,
        });
    }

    let lat_pts: Vec<Pareto2dPoint> = entries
        .iter()
        .filter_map(|e| {
            e.objectives.tail_latency_p99_ms.map(|lat| Pareto2dPoint {
                arm_label: e.arm_label.clone(),
                x: e.objectives.quality_score,
                y: lat,
                on_6d_frontier: e.on_frontier,
            })
        })
        .collect();
    if !lat_pts.is_empty() {
        projections.push(Pareto2dProjection {
            name: "quality_vs_tail_latency".to_owned(),
            x_axis: "quality_and_validity_score (higher is better)".to_owned(),
            y_axis: "tail_latency_p99_ms (lower is better)".to_owned(),
            points: lat_pts,
        });
    }

    projections
}

/// Builds Level 4 6D Pareto frontier & exact Hypervolume evaluations for every
/// full scope present in `views`, respecting 14-day review holds, the hard
/// `>= 95%` verified validity feasibility floor and the required measurements
/// and prices for every otherwise eligible arm.
///
/// # Errors
///
/// Returns [`PublishError::LinearWeightedScoringRejected`] if `scoring_policy`
/// is [`ParetoScoringPolicy::LinearWeightedComposite`].
#[expect(
    clippy::too_many_lines,
    reason = "Level 4 6D Pareto builder keeps hold deferral, 95% feasibility gating, price unavailability, dominance, and exact Hypervolume cohesive"
)]
pub(crate) fn build_level4_pareto_scopes(
    views: &[CellThreePlusOneViews],
    arm_holds: &BTreeMap<String, HoldStatus>,
    excluded_tools: &[ExcludedRecoveryTool],
    ineligible_rival_cells: &BTreeSet<CellEligibilityKey>,
    scoring_policy: ParetoScoringPolicy,
) -> Result<Vec<Level4ParetoScope>, PublishError> {
    validate_pareto_scoring_policy(scoring_policy)?;

    let mut cells_by_scope: BTreeMap<
        (ConclusionScopeKey, NetworkLatencyProfile),
        Vec<&CellThreePlusOneViews>,
    > = BTreeMap::new();
    for cell in views {
        if cell.is_descriptive() || cell.arm.ends_with("@previous") {
            continue;
        }
        let scope = ConclusionScopeKey::from_cell(cell);
        cells_by_scope
            .entry((scope, cell.network_profile))
            .or_default()
            .push(cell);
    }

    let mut out = Vec::with_capacity(cells_by_scope.len());
    for ((scope, network_profile), cells) in cells_by_scope {
        // 1. Hold-back takes precedence: defer dependent 6D frontier & Hypervolume
        //    whenever any participating arm in scope is under 14-day review.
        let held_arms: Vec<String> = cells
            .iter()
            .filter(|cell| arm_holds.get(&cell.arm).is_some_and(|h| h.is_held()))
            .map(|cell| cell.arm.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !held_arms.is_empty() {
            let reason = format!(
                "deferred 6D Pareto frontier and Hypervolume for `{}` while arm(s) {} remain under 14-day maintainer review",
                scope.family,
                held_arms.join(", ")
            );
            out.push(Level4ParetoScope {
                family: scope.family,
                host_hard_hash: scope.host_hard_hash,
                lifecycle: scope.lifecycle,
                workload_digest: scope.workload_digest,
                workload_size: scope.workload_size,
                compile_axis: scope.compile_axis,
                guarantee_axis: scope.guarantee_axis,
                settings_profile: scope.settings_profile,
                concurrency: scope.concurrency,
                network_profile,
                feasibility_floor: COMPLETION_FEASIBILITY_FLOOR,
                scoring_policy,
                status: DependentConclusionStatus::Deferred { held_arms, reason },
                hypervolume: None,
                reference_box: None,
                frontier_arms: Vec::new(),
                feasible_arms: Vec::new(),
                infeasible_arms: Vec::new(),
                canonical_projections: Vec::new(),
            });
            continue;
        }

        // 2. Hard >= 95% verified validity feasibility floor + telemetry/correctness checks.
        let mut feasible = Vec::new();
        let mut infeasible: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut missing_price_for_feasible = false;
        let mut any_verified_delivery = false;

        for &cell in &cells {
            if ranked_in_scope(cell) && cell.view1_raw.verified_results > 0 {
                any_verified_delivery = true;
            }
            let label = arm_variant_label(&cell.arm, cell.allocator.as_deref());
            let mut reasons = Vec::new();
            if !ranked_in_scope(cell) {
                reasons.push("secondary_allocator_control".to_owned());
            }
            if !cell.invalidation.is_valid() {
                reasons.push(format!("invalidated:{}", cell.invalidation.label()));
            }
            match cell.feasibility {
                FeasibilityStatus::MeetsFloor => {}
                FeasibilityStatus::BelowFloor => {
                    reasons.push("below_95pct_validity_floor".to_owned())
                }
                FeasibilityStatus::Unavailable => {
                    reasons.push("feasibility_unavailable".to_owned())
                }
            }
            if cell.view1_raw.verified_results == 0 {
                reasons.push("zero_verified_deliveries".to_owned());
            }
            if cell.view1_raw.false_success_count > 0 {
                reasons.push("false_success_present".to_owned());
            }
            if is_recovery_excluded(excluded_tools, &cell.arm, &cell.family) {
                reasons.push("missing_recovery_capability".to_owned());
            }
            if ineligible_rival_cells.contains(&CellEligibilityKey::from_cell(cell)) {
                reasons.push("correctness_or_witness_failed".to_owned());
            }
            if cell
                .antibot_w8
                .as_ref()
                .is_some_and(|w8| w8.inconclusive_only)
            {
                reasons.push("w8_rung2_inconclusive_only".to_owned());
            }

            if reasons.is_empty() {
                let Some(arm) = extract_cell_objectives(cell) else {
                    infeasible.insert(label, vec!["rates_unavailable".to_owned()]);
                    continue;
                };
                if arm.objectives.compute_cost_usd_per_1k.is_none() {
                    missing_price_for_feasible = true;
                }
                feasible.push(arm);
            } else {
                infeasible.insert(label, reasons);
            }
        }

        // Only a uniformly inapplicable dimension can have neutral weight.
        // Losing a sample on one peer or on the whole host withholds the score.
        let pss_required = feasible.iter().any(|arm| {
            !matches!(
                arm.view.view2_per_verified.peak_sum_pss_bytes,
                Metric::NotApplicable
            )
        });
        let mut missing_pss = false;
        if pss_required {
            for arm in &feasible {
                if arm.objectives.peak_sum_pss_bytes.is_none() {
                    missing_pss = true;
                    let label = arm_variant_label(&arm.view.arm, arm.view.allocator.as_deref());
                    infeasible.insert(label, vec!["partial_or_missing_pss".to_owned()]);
                }
            }
        }
        let infeasible_arms: Vec<InfeasibleArmNote> = infeasible
            .into_iter()
            .map(|(arm_label, reasons)| InfeasibleArmNote { arm_label, reasons })
            .collect();

        let all_w8_inconclusive_only = !cells.is_empty()
            && cells
                .iter()
                .all(|c| c.antibot_w8.as_ref().is_some_and(|w8| w8.inconclusive_only));

        // A missing tail must not substitute a different quantile or count
        // throughput twice. Hold the score for the entire comparison.
        let missing_tail = feasible
            .iter()
            .any(|arm| arm.objectives.tail_latency_p99_ms.is_none());
        if all_w8_inconclusive_only
            || !any_verified_delivery
            || missing_price_for_feasible
            || missing_pss
            || missing_tail
            || feasible.is_empty()
        {
            let reason = if all_w8_inconclusive_only {
                format!(
                    "6D Pareto rank unavailable for `{}`: all participating W8 cells recorded only inconclusive Rung 2 vendor outcomes",
                    scope.family
                )
            } else if missing_price_for_feasible {
                format!(
                    "6D Pareto rank unavailable for `{}`: missing required compute Price table unit rate or CPU/RAM telemetry",
                    scope.family
                )
            } else if missing_pss {
                format!(
                    "6D Pareto rank unavailable for `{}` without simultaneous sum(PSS) for each eligible arm",
                    scope.family
                )
            } else if missing_tail {
                format!(
                    "6D Pareto rank unavailable for `{}` without p99 for each eligible arm",
                    scope.family
                )
            } else if any_verified_delivery {
                format!(
                    "No eligible arm in `{}` for the 6D Pareto rank",
                    scope.family
                )
            } else {
                format!(
                    "6D Pareto rank unavailable for `{}`: zero verified deliveries across participating arms",
                    scope.family
                )
            };
            out.push(Level4ParetoScope {
                family: scope.family,
                host_hard_hash: scope.host_hard_hash,
                lifecycle: scope.lifecycle,
                workload_digest: scope.workload_digest,
                workload_size: scope.workload_size,
                compile_axis: scope.compile_axis,
                guarantee_axis: scope.guarantee_axis,
                settings_profile: scope.settings_profile,
                concurrency: scope.concurrency,
                network_profile,
                feasibility_floor: COMPLETION_FEASIBILITY_FLOOR,
                scoring_policy,
                status: DependentConclusionStatus::Unavailable { reason },
                hypervolume: None,
                reference_box: None,
                frontier_arms: Vec::new(),
                feasible_arms: Vec::new(),
                infeasible_arms,
                canonical_projections: Vec::new(),
            });
            continue;
        }

        // Canonical sort by arm label before dominance & HV for strict permutation invariance.
        feasible.sort_by_key(|arm| arm_variant_label(&arm.view.arm, arm.view.allocator.as_deref()));

        let ref_box = build_reference_box(&feasible);
        let mut entries: Vec<Pareto6dArmEntry> = Vec::with_capacity(feasible.len());
        let mut frontier_labels: BTreeSet<String> = BTreeSet::new();

        for (idx, arm) in feasible.iter().enumerate() {
            let cell = arm.view;
            let objectives = &arm.objectives;
            let dominated = feasible.iter().enumerate().any(|(other_idx, other)| {
                other_idx != idx && pareto_6d_dominates(&other.objectives, objectives)
            });
            let on_frontier = !dominated;
            let arm_label = arm_variant_label(&cell.arm, cell.allocator.as_deref());
            if on_frontier {
                frontier_labels.insert(arm_label.clone());
            }
            entries.push(Pareto6dArmEntry {
                arm_label,
                arm: cell.arm.clone(),
                allocator: cell.allocator.clone(),
                completion_rate: arm.completion_rate,
                objectives: objectives.clone(),
                normalized_point: normalize_objectives(objectives, &ref_box),
                on_frontier,
                exclusive_hypervolume: 0.0,
            });
        }

        let frontier_points: Vec<[f64; 6]> = entries
            .iter()
            .filter(|e| e.on_frontier)
            .map(|e| e.normalized_point)
            .collect();
        let total_hv = compute_exact_hypervolume_6d(&frontier_points);

        // Compute exact exclusive Hypervolume contribution for each frontier arm.
        let frontier_indices: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.on_frontier)
            .map(|(idx, _)| idx)
            .collect();
        for &fi in &frontier_indices {
            let without: Vec<[f64; 6]> = frontier_indices
                .iter()
                .filter(|&&other| other != fi)
                .map(|&other| entries[other].normalized_point)
                .collect();
            let hv_without = compute_exact_hypervolume_6d(&without);
            entries[fi].exclusive_hypervolume = (total_hv - hv_without).max(0.0);
        }

        let canonical_projections = build_canonical_projections(&entries);

        out.push(Level4ParetoScope {
            family: scope.family,
            host_hard_hash: scope.host_hard_hash,
            lifecycle: scope.lifecycle,
            workload_digest: scope.workload_digest,
            workload_size: scope.workload_size,
            compile_axis: scope.compile_axis,
            guarantee_axis: scope.guarantee_axis,
            settings_profile: scope.settings_profile,
            concurrency: scope.concurrency,
            network_profile,
            feasibility_floor: COMPLETION_FEASIBILITY_FLOOR,
            scoring_policy,
            status: DependentConclusionStatus::Published,
            hypervolume: Some(total_hv),
            reference_box: Some(ref_box),
            frontier_arms: frontier_labels.into_iter().collect(),
            feasible_arms: entries,
            infeasible_arms,
            canonical_projections,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trial_schema::InvalidationState;
    use crate::views::{
        ComputeDensityView, CostValue, DedicatedHostView, ExternalServiceChargesView,
        PerVerifiedView, RawView,
    };

    fn make_cell(
        arm: &str,
        blocks_ok: usize,
        blocks_total: usize,
        goodput: f64,
        pss_mib: u64,
        cost_usd_1k: Option<f64>,
        p99_ms: f64,
    ) -> CellThreePlusOneViews {
        #[expect(clippy::cast_precision_loss, reason = "small test counts")]
        let completion_rate = if blocks_total > 0 {
            blocks_ok as f64 / blocks_total as f64
        } else {
            0.0
        };
        CellThreePlusOneViews {
            campaign: "c".to_owned(),
            host_hard_hash: "sha256:host".to_owned(),
            family: "raw".to_owned(),
            product: arm.to_owned(),
            lifecycle: LifecycleKind::Warm,
            workload_digest: "sha256:w".to_owned(),
            workload_size: Some(100),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            settings_profile: None,
            allocator: None,
            concurrency: 16,
            network_profile: NetworkLatencyProfile::None,
            descriptive_reasons: BTreeSet::new(),
            job_constraints: None,
            http_client: None,
            arm: arm.to_owned(),
            blocks_total,
            blocks_completed: blocks_ok,
            completion_rate: Some(completion_rate),
            descriptive_delivery: None,
            feasibility: FeasibilityStatus::from_counts(blocks_ok, blocks_total),
            invalidation: InvalidationState::Valid,
            rate_card_version: "goodfetch-price-table.v1".to_owned(),
            view1_raw: RawView {
                throughput_verified_per_sec: Some(goodput),
                harmonic_mean_rate_per_sec: Some(goodput),
                true_window_seconds: 10.0,
                verified_results: if blocks_ok > 0 { 100 } else { 0 },
                false_success_count: 0,
                latency_quantiles: {
                    use crate::open_loop::histogram::{HdrHistogram, QuantileSummary};
                    let mut histogram = HdrHistogram::default_nanos();
                    let nanos = std::time::Duration::from_secs_f64(p99_ms / 1000.0).as_nanos();
                    histogram.record_n(u64::try_from(nanos).unwrap(), 300);
                    Some(QuantileSummary::from_histogram(&histogram))
                },
            },
            view2_per_verified: PerVerifiedView {
                wall_ms_per_verified: Some(1_000.0 / goodput),
                cpu_seconds_per_verified: Some(0.01),
                ram_gb_seconds_per_verified: Some(0.01),
                peak_memory_bytes: Metric::Measured(pss_mib * 1024 * 1024),
                peak_sum_pss_bytes: Metric::Measured(pss_mib * 1024 * 1024),
                cgroup_peak_bytes: Metric::NotApplicable,
                max_child_rss_bytes: Metric::NotApplicable,
                idle_memory_bytes: Metric::NotApplicable,
            },
            view3_dedicated_host: DedicatedHostView {
                dedicated_host_seconds: 10.0,
                usd_per_1k_verified: cost_usd_1k.map_or_else(CostValue::unknown, CostValue::Usd),
            },
            view4_compute_density: ComputeDensityView {
                cpu_seconds_per_1k_verified: Some(10.0),
                ram_gb_seconds_per_1k_verified: Some(10.0),
                usd_per_1k_verified: cost_usd_1k.map_or_else(CostValue::unknown, CostValue::Usd),
            },
            external_service_charges: ExternalServiceChargesView::not_applicable(),
            mean_extraction_f1: None,
            mean_extraction_rouge_lsum: None,
            antibot_w8: None,
        }
    }

    #[test]
    fn exact_hypervolume_matches_analytical_2d_3d_and_6d_and_is_order_invariant() {
        // 2D embedded in 6D (dims 2..6 = 1.0): P1=(0.8,0.3), P2=(0.4,0.9) -> exact area = 0.48
        let p1 = [0.8, 0.3, 1.0, 1.0, 1.0, 1.0];
        let p2 = [0.4, 0.9, 1.0, 1.0, 1.0, 1.0];
        let hv_ab = compute_exact_hypervolume_6d(&[p1, p2]);
        let hv_reversed = compute_exact_hypervolume_6d(&[p2, p1]);
        assert!((hv_ab - 0.48).abs() < 1e-12, "expected 0.48, got {hv_ab}");
        assert!((hv_ab - hv_reversed).abs() < 1e-15);

        // 3D embedded in 6D: P1=(0.5,0.5,1.0), P2=(1.0,0.2,0.5) -> vol = 0.25 + 0.10 - 0.05 = 0.30
        let q1 = [0.5, 0.5, 1.0, 1.0, 1.0, 1.0];
        let q2 = [1.0, 0.2, 0.5, 1.0, 1.0, 1.0];
        let hv3 = compute_exact_hypervolume_6d(&[q1, q2]);
        assert!((hv3 - 0.30).abs() < 1e-12, "expected 0.30, got {hv3}");

        // Full 6D union of two boxes: vol(A) + vol(B) - vol(A ∩ B)
        let a = [0.8, 0.6, 0.9, 0.7, 0.5, 0.4];
        let b = [0.5, 0.9, 0.6, 0.8, 0.7, 0.9];
        let vol_a: f64 = a.iter().product();
        let vol_b: f64 = b.iter().product();
        let vol_inter: f64 = a.iter().zip(b.iter()).map(|(x, y)| x.min(*y)).product();
        let expected_6d = vol_a + vol_b - vol_inter;
        let vol_6d_fwd = compute_exact_hypervolume_6d(&[a, b]);
        let vol_6d_rev = compute_exact_hypervolume_6d(&[b, a]);
        assert!(
            (vol_6d_fwd - expected_6d).abs() < 1e-12,
            "expected {expected_6d}, got {vol_6d_fwd}"
        );
        assert_eq!(vol_6d_fwd.to_bits(), vol_6d_rev.to_bits());
    }

    #[test]
    fn linear_weighted_scoring_is_rejected_and_non_convex_frontier_keeps_middle_arm() {
        assert!(matches!(
            validate_pareto_scoring_policy(ParetoScoringPolicy::LinearWeightedComposite),
            Err(PublishError::LinearWeightedScoringRejected)
        ));

        // Non-convex trade-off across latency/cost: A=(10ms,$100), B=(60ms,$60), C=(100ms,$10).
        // Under ANY linear weight w*lat + (1-w)*cost, B loses to min(A, C), yet B is strictly Pareto-optimal!
        let a = make_cell("arm-a", 100, 100, 100.0, 50, Some(100.0), 10.0);
        let b = make_cell("arm-b", 100, 100, 100.0, 50, Some(60.0), 60.0);
        let c = make_cell("arm-c", 100, 100, 100.0, 50, Some(10.0), 100.0);
        let scopes = build_level4_pareto_scopes(
            &[a, b, c],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .expect("6D Pareto");
        assert_eq!(scopes.len(), 1);
        assert_eq!(
            scopes[0].frontier_arms,
            vec!["arm-a", "arm-b", "arm-c"],
            "non-convex balanced arm-b must stay on 6D Pareto frontier"
        );
        let hv = scopes[0].hypervolume.expect("hypervolume");
        assert!(hv > 0.0 && hv <= 1.0);
        for entry in &scopes[0].feasible_arms {
            assert!(
                entry.exclusive_hypervolume > 0.0,
                "each non-convex frontier arm must have positive exclusive HV: {entry:?}"
            );
        }
    }

    #[rstest::rstest]
    #[case::no_histogram(0)]
    #[case::only_median(10)]
    #[case::only_p95(298)]
    fn missing_measured_p99_withholds_the_six_dimension_score(#[case] samples: u64) {
        use crate::open_loop::histogram::{HdrHistogram, QuantileSummary};

        let measured = make_cell("measured", 100, 100, 400.0, 40, Some(0.10), 8.0);
        let mut sparse = make_cell("sparse", 100, 100, 800.0, 30, Some(0.05), 1.0);
        sparse.view1_raw.latency_quantiles = (samples > 0).then(|| {
            let mut histogram = HdrHistogram::default_nanos();
            histogram.record_n(5_000_000, samples);
            QuantileSummary::from_histogram(&histogram)
        });
        let entries = build_level4_pareto_scopes(
            &[measured, sparse],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        let scope = &entries[0];
        assert!(matches!(
            scope.status,
            DependentConclusionStatus::Unavailable { .. }
        ));
        assert!(scope.hypervolume.is_none());
        assert!(scope.reference_box.is_none());
        assert_eq!(scope.frontier_arms, Vec::<String>::new());
        assert_eq!(scope.feasible_arms, Vec::<Pareto6dArmEntry>::new());
        assert_eq!(
            scope.canonical_projections,
            Vec::<Pareto2dProjection>::new()
        );
    }

    #[rstest::rstest]
    #[case::missing_tail(None, false)]
    #[case::measured_tail(Some(5.0), true)]
    fn a_faster_arm_needs_a_measured_p99_to_dominate(
        #[case] tail_latency_p99_ms: Option<f64>,
        #[case] dominates: bool,
    ) {
        let measured = Pareto6dObjectives {
            verified_goodput: 400.0,
            quality_score: 1.0,
            stealth_score: None,
            peak_sum_pss_bytes: Some(40 * 1024 * 1024),
            compute_cost_usd_per_1k: Some(0.10),
            tail_latency_p99_ms: Some(8.0),
        };
        let faster = Pareto6dObjectives {
            verified_goodput: 800.0,
            peak_sum_pss_bytes: Some(30 * 1024 * 1024),
            compute_cost_usd_per_1k: Some(0.05),
            tail_latency_p99_ms,
            ..measured
        };
        assert_eq!(pareto_6d_dominates(&faster, &measured), dominates);
    }

    #[test]
    fn inapplicable_pss_stays_inactive_when_no_eligible_arm_uses_it() {
        let mut left = make_cell("left", 100, 100, 400.0, 40, Some(0.10), 8.0);
        let mut right = make_cell("right", 100, 100, 700.0, 50, Some(0.05), 1.0);
        let mut excluded = make_cell("excluded", 94, 100, 800.0, 30, Some(0.04), 0.5);
        left.view2_per_verified.peak_sum_pss_bytes = Metric::NotApplicable;
        right.view2_per_verified.peak_sum_pss_bytes = Metric::NotApplicable;
        excluded.view2_per_verified.peak_sum_pss_bytes = Metric::partial(200, "late sampler");
        let scopes = build_level4_pareto_scopes(
            &[left, right, excluded],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .unwrap();
        let scope = &scopes[0];
        assert_eq!(scope.status, DependentConclusionStatus::Published);
        assert_eq!(scope.feasible_arms.len(), 2);
        assert!(
            scope
                .reference_box
                .as_ref()
                .unwrap()
                .nadir_pss_bytes
                .is_none()
        );
        assert!(scope.hypervolume.is_some());
    }

    const NO_PSS: Metric<u64> = Metric::Missing(crate::types::MissingReason::NoSamplesCollected {});

    #[rstest::rstest]
    #[case::all_missing(NO_PSS, NO_PSS)]
    #[case::all_denied(Metric::Denied, Metric::Denied)]
    #[case::one_missing(Metric::Measured(5), NO_PSS)]
    #[case::one_partial(Metric::partial(20, "late sampler"), Metric::Measured(5))]
    #[case::incomplete_coverage(Metric::NotApplicable, Metric::Measured(5))]
    #[case::unsupported(Metric::Unsupported, Metric::Unsupported)]
    #[case::zero(Metric::Measured(5), Metric::Measured(0))]
    fn incomplete_pss_withholds_the_full_pareto_comparison(
        #[case] a: Metric<u64>,
        #[case] b: Metric<u64>,
    ) {
        let mut left = make_cell("left", 100, 100, 400.0, 40, Some(0.10), 8.0);
        let mut right = make_cell("right", 100, 100, 700.0, 50, Some(0.05), 1.0);
        left.view2_per_verified.peak_sum_pss_bytes = a;
        right.view2_per_verified.peak_sum_pss_bytes = b;
        let scopes = build_level4_pareto_scopes(
            &[left, right],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .unwrap();
        let scope = &scopes[0];
        assert!(matches!(
            scope.status,
            DependentConclusionStatus::Unavailable { .. }
        ));
        assert!(scope.hypervolume.is_none());
        assert!(scope.reference_box.is_none());
        assert_eq!(scope.frontier_arms, Vec::<String>::new());
        assert_eq!(
            scope.canonical_projections,
            Vec::<Pareto2dProjection>::new()
        );
        assert!(
            scope
                .infeasible_arms
                .iter()
                .any(|arm| arm.reasons.iter().any(|r| r == "partial_or_missing_pss"))
        );
    }

    #[rstest::rstest]
    #[case::missing_cpu(None, Some(10.0))]
    #[case::missing_ram(Some(10.0), None)]
    fn no_compute_winner_when_either_resource_component_is_unknown(
        #[case] cpu: Option<f64>,
        #[case] ram: Option<f64>,
    ) {
        let valid = make_cell("valid", 100, 100, 500.0, 50, Some(0.10), 10.0);
        let mut partial = make_cell("partial", 100, 100, 900.0, 40, Some(0.01), 5.0);
        partial.view4_compute_density.cpu_seconds_per_1k_verified = cpu;
        partial.view4_compute_density.ram_gb_seconds_per_1k_verified = ram;
        let scopes = build_level4_pareto_scopes(
            &[valid, partial],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .expect("6D Pareto");
        assert!(matches!(
            scopes[0].status,
            DependentConclusionStatus::Unavailable { .. }
        ));
        assert_eq!(scopes[0].frontier_arms, Vec::<String>::new());
        assert!(scopes[0].hypervolume.is_none());
    }

    #[test]
    fn enforces_95_percent_floor_prevents_98_dominating_99_and_marks_missing_price_unavailable() {
        // 94/100 arm has 10x raw throughput but MUST be excluded as below 95% floor!
        let fast_broken = make_cell("fast-94", 94, 100, 10_000.0, 10, Some(0.01), 1.0);
        let valid_95 = make_cell("valid-95", 95, 100, 500.0, 50, Some(0.10), 10.0);
        let faster_98 = make_cell("faster-98", 98, 100, 900.0, 40, Some(0.08), 8.0);
        let cleaner_99 = make_cell("cleaner-99", 99, 100, 600.0, 45, Some(0.09), 9.0);

        let scopes = build_level4_pareto_scopes(
            &[fast_broken, valid_95, faster_98, cleaner_99],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .expect("6D Pareto");
        let s = &scopes[0];
        assert_eq!(s.status, DependentConclusionStatus::Published);
        assert!(!s.frontier_arms.contains(&"fast-94".to_owned()));
        assert!(s.infeasible_arms.iter().any(|n| {
            n.arm_label == "fast-94" && n.reasons.contains(&"below_95pct_validity_floor".to_owned())
        }));
        // faster-98 cannot dominate cleaner-99 because quality_score is maximized (0.99 > 0.98).
        assert!(s.frontier_arms.contains(&"cleaner-99".to_owned()));
        assert!(s.frontier_arms.contains(&"faster-98".to_owned()));
        // valid-95 is dominated by cleaner-99 on all 6 dimensions.
        assert!(!s.frontier_arms.contains(&"valid-95".to_owned()));

        // Missing compute price -> Unavailable rank.
        let unpriced = make_cell("unpriced", 100, 100, 500.0, 50, None, 10.0);
        let unpriced_scopes = build_level4_pareto_scopes(
            &[unpriced],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .expect("unpriced scope");
        assert!(matches!(
            unpriced_scopes[0].status,
            DependentConclusionStatus::Unavailable { .. }
        ));
        assert!(unpriced_scopes[0].hypervolume.is_none());
        assert_eq!(unpriced_scopes[0].frontier_arms, Vec::<String>::new());
    }

    fn make_w8_summary(
        rate: Option<f64>,
        inconclusive_only: bool,
    ) -> crate::antibot_w8::W8CellSummary {
        use crate::antibot_w8::{
            AccessMode, BrowserEngine, ChallengeRung, FingerprintMethod, W8AccessDimensions,
            W8CellSummary, W8InconclusiveVendorNote,
        };
        let dims = W8AccessDimensions::new(
            FingerprintMethod::Engine,
            BrowserEngine::Chromium,
            AccessMode::Stealth,
            159,
            None,
        );
        W8CellSummary {
            dimensions: dims,
            rungs: vec![ChallengeRung::Rung1Local, ChallengeRung::Rung2Online],
            tasks_verified: u64::from(!inconclusive_only) * 8,
            tasks_refuted: if inconclusive_only { 0 } else { 2 },
            tasks_inconclusive: if inconclusive_only { 3 } else { 0 },
            tasks_unavailable: 0,
            rung1_verified: u64::from(!inconclusive_only) * 8,
            rung1_total: u64::from(!inconclusive_only) * 8,
            rung2_verified: 0,
            rung2_refuted: if inconclusive_only { 0 } else { 2 },
            rung2_inconclusive: if inconclusive_only { 3 } else { 0 },
            rung2_unavailable: 0,
            factual_verification_rate: rate,
            inconclusive_only,
            inconclusive_vendors: if inconclusive_only {
                vec![W8InconclusiveVendorNote {
                    vendor: "turnstile".to_owned(),
                    task_id: "challenges/1".to_owned(),
                    reason: "out_of_quota".to_owned(),
                }]
            } else {
                Vec::new()
            },
        }
    }

    #[test]
    fn w8_pareto_uses_factual_verification_rate_and_marks_inconclusive_only_unavailable() {
        // 1. When `antibot_w8` is present, stealth_score uses factual_verification_rate
        //    (clamped to [0, 1]) and NEVER falls back to completion_rate.
        let mut arm_high_stealth = make_cell("collie", 100, 100, 50.0, 120, Some(0.20), 20.0);
        arm_high_stealth.family = "w8-antibot".to_owned();
        arm_high_stealth.antibot_w8 = Some(make_w8_summary(Some(0.95), false));

        let mut arm_lower_stealth = make_cell("patchright", 100, 100, 80.0, 100, Some(0.15), 15.0);
        arm_lower_stealth.family = "w8-antibot".to_owned();
        arm_lower_stealth.antibot_w8 = Some(make_w8_summary(Some(0.60), false));

        let mut arm_inconclusive = make_cell("camoufox", 100, 100, 90.0, 90, Some(0.10), 10.0);
        arm_inconclusive.family = "w8-antibot".to_owned();
        arm_inconclusive.antibot_w8 = Some(make_w8_summary(None, true));

        // Direct extraction check: inconclusive cell with 100% completion_rate still has stealth_score == None.
        let inconclusive_obj = extract_cell_objectives(&arm_inconclusive)
            .unwrap()
            .objectives;
        assert_eq!(
            inconclusive_obj.stealth_score, None,
            "W8 cell with factual_verification_rate=None must never fall back to completion_rate"
        );
        let lower_obj = extract_cell_objectives(&arm_lower_stealth)
            .unwrap()
            .objectives;
        assert_eq!(lower_obj.stealth_score, Some(0.60));

        // Mixed scope: inconclusive arm is marked infeasible with `w8_rung2_inconclusive_only`;
        // collie stays on the frontier because its factual_verification_rate (0.95) beats patchright (0.60).
        let mixed_scopes = build_level4_pareto_scopes(
            &[
                arm_high_stealth,
                arm_lower_stealth,
                arm_inconclusive.clone(),
            ],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .expect("mixed W8 6D Pareto");
        assert_eq!(mixed_scopes.len(), 1);
        let mixed = &mixed_scopes[0];
        assert_eq!(mixed.status, DependentConclusionStatus::Published);
        assert!(
            mixed
                .reference_box
                .as_ref()
                .expect("ref box")
                .stealth_active
        );
        assert!(mixed.frontier_arms.contains(&"collie".to_owned()));
        assert!(mixed.frontier_arms.contains(&"patchright".to_owned()));
        assert!(!mixed.frontier_arms.contains(&"camoufox".to_owned()));
        assert!(mixed.infeasible_arms.iter().any(|n| {
            n.arm_label == "camoufox"
                && n.reasons.contains(&"w8_rung2_inconclusive_only".to_owned())
        }));

        // 2. Scope where ALL cells have `w8.inconclusive_only` MUST be Unavailable
        //    (even when blocks completed and verified_results > 0 on synthetic rows).
        let mut arm_inc_2 = arm_inconclusive.clone();
        arm_inc_2.arm = "collie".to_owned();
        arm_inc_2.product = "collie".to_owned();
        let all_inc_scopes = build_level4_pareto_scopes(
            &[arm_inconclusive, arm_inc_2],
            &BTreeMap::new(),
            &[],
            &BTreeSet::new(),
            ParetoScoringPolicy::Pareto6dHypervolume,
        )
        .expect("all-inconclusive W8 scope");
        assert_eq!(all_inc_scopes.len(), 1);
        assert!(
            matches!(
                all_inc_scopes[0].status,
                DependentConclusionStatus::Unavailable { .. }
            ),
            "all-inconclusive W8 scope must be Unavailable, got {:?}",
            all_inc_scopes[0].status
        );
        assert!(all_inc_scopes[0].hypervolume.is_none());
        assert_eq!(all_inc_scopes[0].frontier_arms, Vec::<String>::new());
        assert_eq!(all_inc_scopes[0].infeasible_arms.len(), 2);
        for note in &all_inc_scopes[0].infeasible_arms {
            assert!(
                note.reasons
                    .contains(&"w8_rung2_inconclusive_only".to_owned()),
                "missing w8_rung2_inconclusive_only reason on {note:?}"
            );
        }
    }
}
