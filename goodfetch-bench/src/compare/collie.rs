//! Collie Guard-on vs Guard-off scenario row catalog, target placement, Guard
//! per-action gap, Collie price table (Guard + Interception + egress relay from
//! `#2319`), and Markdown report rendering (`#2440`, `#2282`).
//!
//! Size: one concern — the Collie Guard-on vs Guard-off scenario report
//! builder, stratified per-axis aggregation, price table loader, and Markdown
//! renderer kept together alongside their schema types.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ablation::{AblationProduct, AblationReport};
pub use crate::collie_actions::{
    ActionOutcomeTotals, ActionTaskExpectation, ActionTaskOutcome, ActionTaskOutcomeKind,
    ActionTrialVerdict, ActionabilityPageResult, ActionabilityTaskPlan, COLLIE_ACTION_TIMEOUT_MS,
    CollieActionSummary, CollieGuardMode, CollieSameWorkVerdict, CollieStep,
    ForcedDispatchGuarantee, ForcedDispatchViolation, PlannedActionTask, ProvenanceGuardAudit,
    ToolActionReply, audit_provenance_unguarded, canonical_actionability_expectation,
    collie_actionability_tasks, collie_smoke_actionability_tasks, total_planned_actions,
    verify_collie_same_work,
};
use crate::competitor::{CompileAxis, GuaranteeAxis};
use crate::schema::MicroError;
use crate::trial_schema::Layer3TrialRecord;

/// Canonical scenario identifier for the Collie Guard-on / Guard-off comparison.
pub const COLLIE_SCENARIO_NAME: &str = "collie";

/// Arm identifier for Collie with the Guard enabled (`force: false`).
pub const COLLIE_GUARD_ON_ARM: &str = "collie";

/// Arm identifier for Collie with the Guard disabled (`force: true` on every action).
pub const COLLIE_GUARD_OFF_ARM: &str = "collie-guard-off";

/// Arm identifier for Playwright default (`force: false`).
pub const PLAYWRIGHT_GUARD_ON_ARM: &str = "playwright";

/// Arm identifier for Playwright with `force: true` on every action (`#2440` Q6).
pub const PLAYWRIGHT_GUARD_OFF_ARM: &str = "playwright-guard-off";

/// Static specification of one built-in row in the Collie scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CollieRowSpec {
    /// Arm identifier recorded in trial ledgers and reports.
    pub arm: &'static str,
    /// Underlying competitor manifest slug in `goodfetch-bench/competitors/`.
    pub competitor: &'static str,
    /// Guard mode (`guard-on` or `guard-off`).
    pub guard_mode: CollieGuardMode,
    /// Whether `force` is passed on every locator action.
    pub force_every_action: bool,
    /// Transport used to drive the browser (`raw-json-rpc` or `playwright-api`).
    pub transport: &'static str,
}

const COLLIE_SCENARIO_ROWS: [CollieRowSpec; 4] = [
    CollieRowSpec {
        arm: COLLIE_GUARD_ON_ARM,
        competitor: "collie",
        guard_mode: CollieGuardMode::GuardOn,
        force_every_action: false,
        transport: "raw-json-rpc",
    },
    CollieRowSpec {
        arm: COLLIE_GUARD_OFF_ARM,
        competitor: "collie",
        guard_mode: CollieGuardMode::GuardOff,
        force_every_action: true,
        transport: "raw-json-rpc",
    },
    CollieRowSpec {
        arm: PLAYWRIGHT_GUARD_ON_ARM,
        competitor: "playwright",
        guard_mode: CollieGuardMode::GuardOn,
        force_every_action: false,
        transport: "playwright-api",
    },
    CollieRowSpec {
        arm: PLAYWRIGHT_GUARD_OFF_ARM,
        competitor: "playwright",
        guard_mode: CollieGuardMode::GuardOff,
        force_every_action: true,
        transport: "playwright-api",
    },
];

/// Returns the canonical rows of the Collie scenario: both Guard-on and
/// Guard-off rows for Collie (`force` on every action, over raw JSON-RPC) and
/// Playwright (`force: true`).
#[must_use]
pub const fn collie_scenario_rows() -> &'static [CollieRowSpec] {
    &COLLIE_SCENARIO_ROWS
}

/// Expands a competitor participating in the `"collie"` scenario into the
/// `(arm_name, guard_mode)` execution rows scheduled in each paired block.
#[must_use]
pub fn expand_collie_competitor_rows(competitor_name: &str) -> Vec<(String, CollieGuardMode)> {
    match competitor_name {
        "collie" => vec![
            (COLLIE_GUARD_ON_ARM.to_owned(), CollieGuardMode::GuardOn),
            (COLLIE_GUARD_OFF_ARM.to_owned(), CollieGuardMode::GuardOff),
        ],
        "playwright" => vec![
            (PLAYWRIGHT_GUARD_ON_ARM.to_owned(), CollieGuardMode::GuardOn),
            (
                PLAYWRIGHT_GUARD_OFF_ARM.to_owned(),
                CollieGuardMode::GuardOff,
            ),
        ],
        other => vec![(other.to_owned(), CollieGuardMode::GuardOff)],
    }
}

/// Which Collie row a tool is read against, determined by the Proving ground
/// `actionability/*` pages it got right relative to Playwright's default row
/// (`#2440` Q5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "row", rename_all = "snake_case")]
pub enum CollieRowPlacement {
    /// Got right every `actionability/*` page that Playwright's default row got right.
    GuardOn,
    /// Missed at least one `actionability/*` page that Playwright's default row
    /// got right, so it is read against Collie's Guard-off row (`#2440` Q5).
    GuardOff {
        /// Proving ground actionability task IDs Playwright's default row got
        /// right that this row missed.
        missed_pages: Vec<String>,
    },
    /// Placement could not be determined because Playwright's default row or
    /// this row had no actionability results.
    NotPlaced {
        /// Diagnostic explaining why placement could not be decided.
        reason: String,
    },
}

fn default_forced_dispatch_contract_ok() -> bool {
    true
}

/// Per-row aggregated summary in a [`CollieScenarioReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "serializable comparison row summary exposes independent boolean flags (force_every_action, same_work_ok, forced_dispatch_contract_ok, can_win)"
)]
pub struct CollieRowSummary {
    /// Arm identifier (`collie`, `collie-guard-off`, `playwright`, `playwright-guard-off`, etc.).
    pub arm: String,
    /// Guard mode (`guard-on` or `guard-off`).
    pub guard_mode: CollieGuardMode,
    /// Whether `force` was set on every action.
    pub force_every_action: bool,
    /// Total actions attempted across active trials of this arm.
    pub actions_attempted: u64,
    /// Total actions succeeded across active trials of this arm.
    pub actions_succeeded: u64,
    /// Median wall milliseconds per attempted action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms_per_action: Option<f64>,
    /// Median CPU milliseconds per attempted action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms_per_action: Option<f64>,
    /// Median CDP commands per attempted action (when reported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_commands_per_action: Option<f64>,
    /// Peak resident memory observed across active trials (`memory.peak`).
    pub peak_memory_bytes: u64,
    /// Count of distinct `actionability/*` pages got right in every active trial.
    pub actionability_pages_right: u64,
    /// Count of distinct `actionability/*` pages run.
    pub actionability_pages_ran: u64,
    /// Distinct `actionability/*` pages missed in at least one active trial.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missed_pages: Vec<String>,
    /// For Collie rows: total Provenance `forced_action` + `unguarded: true` entries audited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_unguarded_actions: Option<u64>,
    /// Whether every active trial of this arm passed the same-work (including Provenance) check.
    pub same_work_ok: bool,
    /// Aggregated independent action witness totals separating expected successes,
    /// persistent-duplicate refusals, other refusals, tool failures, site-contradicted
    /// successes, and invalid observations (`#4779`).
    #[serde(default)]
    pub action_totals: ActionOutcomeTotals,
    /// Whether every active trial of this arm upheld all applicable forced-dispatch guarantees (`#4779`).
    #[serde(default = "default_forced_dispatch_contract_ok")]
    pub forced_dispatch_contract_ok: bool,
    /// Whether this arm is eligible to win comparison rows (`false` whenever any forced
    /// dispatch lacked an intended effect, any task failed/was contradicted, or any
    /// observation was invalid; `#4779`).
    #[serde(default)]
    pub can_win: bool,
    /// Representative per-task outcomes from the independent action witness preserving
    /// the responsible arm (`#4779`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_outcomes: Vec<ActionTaskOutcome>,
    /// Which Collie row this tool is placed against (`GuardOn` vs `GuardOff`).
    pub placement: CollieRowPlacement,
}

/// Measured gap between Collie's Guard-on and Guard-off rows per action (the
/// Guard's price, `#2440` Q4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollieGuardGap {
    /// Collie Guard-on wall time per action (ms).
    pub guard_on_wall_ms_per_action: f64,
    /// Collie Guard-off wall time per action (ms).
    pub guard_off_wall_ms_per_action: f64,
    /// Guard price in wall time per action (`guard_on - guard_off`, ms).
    pub delta_wall_ms_per_action: f64,
    /// Guard overhead percentage relative to Guard-off (`delta / guard_off * 100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overhead_percent: Option<f64>,
    /// Collie Guard-on CPU time per action (ms).
    pub guard_on_cpu_ms_per_action: f64,
    /// Collie Guard-off CPU time per action (ms).
    pub guard_off_cpu_ms_per_action: f64,
    /// Guard price in CPU time per action (`guard_on - guard_off`, ms).
    pub delta_cpu_ms_per_action: f64,
    /// Guard price in CDP commands per action (`guard_on - guard_off`), when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_cdp_commands_per_action: Option<f64>,
}

/// Non-blocking target reading for one Collie row (`#2440` AC 4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollieTargetReading {
    /// Collie row (`"collie"` or `"collie-guard-off"`).
    pub collie_row: String,
    /// Tool this Collie row's target is read against (`None` if no qualifying tool ran).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_tool: Option<String>,
    /// Human-readable rule stating which tool the target is read against.
    pub target_rule: String,
    /// Collie row median wall ms/action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collie_wall_ms_per_action: Option<f64>,
    /// Target tool median wall ms/action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_wall_ms_per_action: Option<f64>,
    /// Gap `collie - target` in ms/action (negative means Collie is faster).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_ms_per_action: Option<f64>,
    /// Always `false`: neither Collie target blocks (`#2440` AC 4).
    pub blocks: bool,
    /// Explicit non-blocking disclosure printed in the report.
    pub non_blocking_note: String,
}

/// Optional `#2319` page-load control readings (Interception & Egress relay on
/// `/plain`) joined into Collie's price table alongside the Guard (`#2440`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageLoadControlReadings {
    /// Interception marginal wall-time cost in ms/page-load from `#2319` (`/plain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interception_delta_wall_ms: Option<f64>,
    /// Interception marginal CPU cost in ms/page-load from `#2319` (`/plain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interception_delta_cpu_ms: Option<f64>,
    /// Optional note describing how the Interception reading was obtained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interception_note: Option<String>,
    /// Egress relay marginal wall-time cost in ms/page-load from `#2319` (`/plain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_relay_delta_wall_ms: Option<f64>,
    /// Egress relay marginal CPU cost in ms/page-load from `#2319` (`/plain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_relay_delta_cpu_ms: Option<f64>,
    /// Optional note describing how the Egress relay reading was obtained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_relay_note: Option<String>,
}

impl PageLoadControlReadings {
    /// Extracts `#2319` `/plain` Interception (`+filter_lists`) and Egress relay
    /// (`+egress_proxy`) marginal readings from a Layer 2 Collie [`AblationReport`].
    #[must_use]
    pub fn from_ablation_report(report: &AblationReport) -> Option<Self> {
        if report.product != AblationProduct::Collie {
            return None;
        }
        let mut out = Self::default();
        for row in &report.rows {
            if row.plan.page.as_deref() != Some("/plain") {
                continue;
            }
            let Some(marginal) = &row.marginal else {
                continue;
            };
            match row.plan.name.as_str() {
                "+filter_lists" => {
                    out.interception_delta_wall_ms = Some(marginal.delta_wall_ms);
                    out.interception_delta_cpu_ms = Some(marginal.delta_cpu_s * 1_000.0);
                    out.interception_note = Some(
                        "from Layer 2 Collie ablation `+filter_lists` on /plain (#2319)".to_owned(),
                    );
                }
                "+egress_proxy" => {
                    out.egress_relay_delta_wall_ms = Some(marginal.delta_wall_ms);
                    out.egress_relay_delta_cpu_ms = Some(marginal.delta_cpu_s * 1_000.0);
                    out.egress_relay_note = Some(
                        "from Layer 2 Collie ablation `+egress_proxy` on /plain (#2319)".to_owned(),
                    );
                }
                _ => {}
            }
        }
        (out.interception_delta_wall_ms.is_some() || out.egress_relay_delta_wall_ms.is_some())
            .then_some(out)
    }
}

/// Loads `#2319` `/plain` Interception (`+filter_lists`) and Egress relay
/// (`+egress_proxy`) readings from a Layer 2 Collie [`AblationReport`] JSON
/// file supplied via `--collie-ablation <PATH>` (`#2440`).
///
/// # Errors
///
/// Returns [`MicroError::Io`] if the file cannot be read, [`MicroError::Json`]
/// if it is not a valid [`AblationReport`], or [`MicroError::InvalidArgument`]
/// if the report is not a measured Collie ablation containing `/plain`
/// `+filter_lists` or `+egress_proxy` marginal deltas.
#[expect(
    clippy::disallowed_methods,
    reason = "reads a user-specified Layer 2 Collie ablation JSON report synchronously at CLI/campaign startup (STYLE.md)"
)]
pub fn load_collie_ablation_readings(path: &Path) -> Result<PageLoadControlReadings, MicroError> {
    let raw = std::fs::read_to_string(path).map_err(|source| MicroError::Io {
        context: format!("reading `--collie-ablation` report `{}`", path.display()),
        source,
    })?;
    let report: AblationReport = serde_json::from_str(&raw).map_err(|source| MicroError::Json {
        context: format!(
            "parsing `--collie-ablation` AblationReport `{}`",
            path.display()
        ),
        source,
    })?;
    PageLoadControlReadings::from_ablation_report(&report).ok_or_else(|| {
        MicroError::InvalidArgument(format!(
            "`--collie-ablation` `{}` did not contain measured Collie ablation `/plain` `+filter_lists` or `+egress_proxy` readings (product={})",
            path.display(),
            report.product.label()
        ))
    })
}

/// One row of Collie's price table (Guard, Interception, Egress relay; `#2440`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColliePriceRow {
    /// Control name (`"Guard"`, `"Interception"`, `"Egress relay"`).
    pub control: String,
    /// Measurement source (`#2440` or `#2319`).
    pub source: String,
    /// Unit of measurement (`"ms/action"` or `"ms/page-load"`).
    pub unit: String,
    /// Measured marginal wall-time cost (`None` when not measured in this run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_wall_ms: Option<f64>,
    /// Measured marginal CPU cost (`None` when not measured in this run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_cpu_ms: Option<f64>,
    /// Status (`"measured"` or `"not_measured_in_run"`).
    pub status: String,
    /// Context note printed beside the row.
    pub note: String,
}

/// Stratified per-`(compile_axis, guarantee_axis)` summary inside a
/// [`CollieScenarioReport`] (`#2440`).
///
/// Pairing strictly within each `(compile_axis, guarantee_axis)` cell ensures
/// `Peak x Default` (5 extra Collie controls active) is never pooled with
/// `Matched` cells (`Base x Matched`, `Peak x Matched`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollieCellReport {
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Summary for every row executed in this `(compile_axis, guarantee_axis)` cell.
    pub rows: Vec<CollieRowSummary>,
    /// Gap between Collie's Guard-on and Guard-off rows per action in this cell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_gap: Option<CollieGuardGap>,
    /// Target reading for Collie Guard-on in this cell (against Playwright default; non-blocking).
    pub guard_on_target: CollieTargetReading,
    /// Target reading for Collie Guard-off in this cell (against the fastest
    /// Guard-off contender in this cell; non-blocking).
    pub guard_off_target: CollieTargetReading,
}

/// Complete Collie scenario section attached to [`super::CompetitiveReport`]
/// whenever active `"collie"` trials are present (`#2440`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollieScenarioReport {
    /// Compile axis of the primary cell supplying the headline price table.
    pub primary_compile_axis: CompileAxis,
    /// Guarantee axis of the primary cell supplying the headline price table.
    pub primary_guarantee_axis: GuaranteeAxis,
    /// Stratified per-`(compile_axis, guarantee_axis)` cell reports, ordered
    /// deterministically by `(compile_axis, guarantee_axis)`.
    pub cells: Vec<CollieCellReport>,
    /// Collie's price table: Guard (`#2440`, from the primary cell),
    /// Interception (`#2319`), and Egress relay (`#2319`).
    pub price_table: Vec<ColliePriceRow>,
    /// Explicit invariant: neither Collie target blocks (`#2440` AC 4).
    pub neither_target_blocks: bool,
}

impl CollieScenarioReport {
    /// Looks up the stratified cell report for `(compile_axis, guarantee_axis)`.
    #[must_use]
    pub fn cell(
        &self,
        compile_axis: CompileAxis,
        guarantee_axis: GuaranteeAxis,
    ) -> Option<&CollieCellReport> {
        self.cells
            .iter()
            .find(|c| c.compile_axis == compile_axis && c.guarantee_axis == guarantee_axis)
    }

    /// Returns the primary cell used for the headline Collie price table
    /// (preferring `Peak x Matched`, then `Base x Matched`, then any `Matched`
    /// cell, then `Peak x Default`).
    #[must_use]
    pub fn primary_cell(&self) -> Option<&CollieCellReport> {
        self.cell(self.primary_compile_axis, self.primary_guarantee_axis)
    }
}

/// Builds a stratified [`CollieScenarioReport`] from active Layer 3 trials
/// whose `family` is `"collie"` (and optional `#2319` page-load control
/// readings), grouping strictly by `(compile_axis, guarantee_axis)`.
///
/// Returns `None` if no active `"collie"` trials exist in `records`.
#[must_use]
pub fn build_collie_scenario_report(
    records: &[Layer3TrialRecord],
    page_load_readings: Option<&PageLoadControlReadings>,
) -> Option<CollieScenarioReport> {
    let mut by_cell: BTreeMap<(CompileAxis, GuaranteeAxis), Vec<&Layer3TrialRecord>> =
        BTreeMap::new();
    for rec in records
        .iter()
        .filter(|r| r.is_active() && r.family == COLLIE_SCENARIO_NAME)
    {
        by_cell
            .entry((rec.key.compile_axis, rec.key.guarantee_axis))
            .or_default()
            .push(rec);
    }
    if by_cell.is_empty() {
        return None;
    }

    let cells: Vec<CollieCellReport> = by_cell
        .into_iter()
        .map(|((compile_axis, guarantee_axis), cell_records)| {
            build_collie_cell_report(compile_axis, guarantee_axis, &cell_records)
        })
        .collect();

    let primary = select_primary_cell(&cells)?;
    let primary_label = format!(
        "{} x {}",
        primary.compile_axis.label(),
        primary.guarantee_axis.label()
    );
    let price_table = build_price_table(
        primary.guard_gap.as_ref(),
        &primary_label,
        page_load_readings,
    );

    Some(CollieScenarioReport {
        primary_compile_axis: primary.compile_axis,
        primary_guarantee_axis: primary.guarantee_axis,
        cells,
        price_table,
        neither_target_blocks: true,
    })
}

fn build_collie_cell_report(
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    cell_records: &[&Layer3TrialRecord],
) -> CollieCellReport {
    let mut by_arm: BTreeMap<String, Vec<&Layer3TrialRecord>> = BTreeMap::new();
    for &rec in cell_records {
        by_arm.entry(rec.key.arm.clone()).or_default().push(rec);
    }

    let pw_verified = by_arm
        .get(PLAYWRIGHT_GUARD_ON_ARM)
        .map(|recs| verified_pages_in_all_trials(recs));

    let mut rows: Vec<CollieRowSummary> = by_arm
        .into_iter()
        .map(|(arm, recs)| summarize_arm(&arm, &recs, pw_verified.as_ref()))
        .collect();
    rows.sort_by_key(|r| arm_display_rank(&r.arm));

    let guard_gap = compute_guard_gap(&rows);
    let guard_on_target = build_guard_on_target(&rows);
    let guard_off_target = build_guard_off_target(&rows);

    CollieCellReport {
        compile_axis,
        guarantee_axis,
        rows,
        guard_gap,
        guard_on_target,
        guard_off_target,
    }
}

fn select_primary_cell(cells: &[CollieCellReport]) -> Option<&CollieCellReport> {
    let preferred = [
        (CompileAxis::Peak, GuaranteeAxis::Matched),
        (CompileAxis::Base, GuaranteeAxis::Matched),
        (CompileAxis::Peak, GuaranteeAxis::Default),
        (CompileAxis::Base, GuaranteeAxis::Default),
    ];
    for (compile, guarantee) in preferred {
        if let Some(cell) = cells
            .iter()
            .find(|c| c.compile_axis == compile && c.guarantee_axis == guarantee)
        {
            return Some(cell);
        }
    }
    cells.first()
}

fn arm_display_rank(arm: &str) -> (u8, String) {
    let rank = match arm {
        COLLIE_GUARD_ON_ARM => 0,
        COLLIE_GUARD_OFF_ARM => 1,
        PLAYWRIGHT_GUARD_ON_ARM => 2,
        PLAYWRIGHT_GUARD_OFF_ARM => 3,
        _ => 4,
    };
    (rank, arm.to_owned())
}

fn verified_pages_in_all_trials(recs: &[&Layer3TrialRecord]) -> BTreeSet<String> {
    let mut all_pages: BTreeSet<String> = BTreeSet::new();
    let mut missed_any: BTreeSet<String> = BTreeSet::new();

    for rec in recs {
        if let Some(summary) = &rec.collie_actions {
            for page in &summary.actionability_results {
                if !page.task.starts_with("actionability/") {
                    continue;
                }
                all_pages.insert(page.task.clone());
                if !page.verified {
                    missed_any.insert(page.task.clone());
                }
            }
        }
    }

    all_pages.difference(&missed_any).cloned().collect()
}

fn resolve_trial_action_witness(arm: &str, rec: &Layer3TrialRecord) -> Option<ActionTrialVerdict> {
    if let Some(witness) = &rec.action_witness {
        return Some(witness.clone());
    }
    let summary = rec
        .collie_actions
        .as_ref()
        .filter(|s| !s.actionability_results.is_empty())?;
    let canonical = collie_actionability_tasks();
    let expected_count = usize::try_from(summary.actionability_pages_ran)
        .ok()
        .filter(|&n| n > 0 && n <= canonical.len())
        .unwrap_or(canonical.len());
    let planned_tasks = canonical
        .into_iter()
        .take(expected_count)
        .map(|p| PlannedActionTask::from_task_plan(&p))
        .collect();
    Some(crate::witness::action::evaluate_action_trial(
        &crate::witness::action::ActionTrialInput {
            arm: arm.to_owned(),
            expected_mode: summary.guard_mode,
            planned_tasks,
            adapter_ok: rec.failed_reason.is_none() && !rec.timed_out,
            summary: Some(summary.clone()),
            enforce_collie_provenance: matches!(arm, COLLIE_GUARD_ON_ARM | COLLIE_GUARD_OFF_ARM),
        },
    ))
}

const fn task_outcome_severity(outcome: &ActionTaskOutcome) -> u8 {
    let kind_rank = match outcome.kind {
        ActionTaskOutcomeKind::ExpectedSuccessVerified
        | ActionTaskOutcomeKind::CorrectlyRefusedPersistentDuplicate
        | ActionTaskOutcomeKind::CorrectlyRefusedOther => 0,
        ActionTaskOutcomeKind::ToolFailed => 2,
        ActionTaskOutcomeKind::InvalidObservation => 3,
        ActionTaskOutcomeKind::ReportedSuccessContradictedBySite => 4,
    };
    if kind_rank == 0 && (outcome.forced_dispatch_no_intended_effect || !outcome.can_win_task) {
        1
    } else {
        kind_rank
    }
}

fn merge_task_outcomes(
    by_task: &mut BTreeMap<String, ActionTaskOutcome>,
    order: &mut Vec<String>,
    incoming: Vec<ActionTaskOutcome>,
) {
    for outcome in incoming {
        if let Some(existing) = by_task.get_mut(&outcome.task) {
            if task_outcome_severity(&outcome) > task_outcome_severity(existing) {
                *existing = outcome;
            }
        } else {
            order.push(outcome.task.clone());
            by_task.insert(outcome.task.clone(), outcome);
        }
    }
}

fn add_action_totals(dst: &mut ActionOutcomeTotals, src: &ActionOutcomeTotals) {
    dst.planned_tasks = dst.planned_tasks.saturating_add(src.planned_tasks);
    dst.expected_success_verified = dst
        .expected_success_verified
        .saturating_add(src.expected_success_verified);
    dst.correctly_refused_persistent_duplicate = dst
        .correctly_refused_persistent_duplicate
        .saturating_add(src.correctly_refused_persistent_duplicate);
    dst.correctly_refused_other = dst
        .correctly_refused_other
        .saturating_add(src.correctly_refused_other);
    dst.tool_failed = dst.tool_failed.saturating_add(src.tool_failed);
    dst.reported_success_contradicted_by_site = dst
        .reported_success_contradicted_by_site
        .saturating_add(src.reported_success_contradicted_by_site);
    dst.invalid_observation = dst
        .invalid_observation
        .saturating_add(src.invalid_observation);
    dst.forced_dispatch_without_intended_effect = dst
        .forced_dispatch_without_intended_effect
        .saturating_add(src.forced_dispatch_without_intended_effect);
}

#[derive(Default)]
struct CollieArmActionAcc {
    wall_per_action: Vec<f64>,
    cpu_per_action: Vec<f64>,
    cdp_per_action: Vec<f64>,
    actions_attempted: u64,
    actions_succeeded: u64,
    provenance_sum: Option<u64>,
    all_tasks: BTreeSet<String>,
    missed_tasks: BTreeSet<String>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "action counts in Collie scenario trials fit cleanly in f64"
)]
fn accumulate_collie_summary(
    acc: &mut CollieArmActionAcc,
    rec: &Layer3TrialRecord,
    summary: &CollieActionSummary,
) {
    acc.actions_attempted = acc
        .actions_attempted
        .saturating_add(summary.actions_attempted);
    acc.actions_succeeded = acc
        .actions_succeeded
        .saturating_add(summary.actions_succeeded);
    if summary.actions_attempted > 0 {
        let denom = summary.actions_attempted as f64;
        acc.wall_per_action.push(rec.wall_ms / denom);
        if let Some(cpu) = rec.usage.cpu.copied_value() {
            acc.cpu_per_action
                .push((cpu.total_seconds() * 1_000.0) / denom);
        }
        if let Some(cdp) = summary.cdp_commands {
            acc.cdp_per_action.push(cdp as f64 / denom);
        }
    }
    if let Some(unguarded) = summary.provenance_unguarded_actions {
        acc.provenance_sum = Some(acc.provenance_sum.unwrap_or(0).saturating_add(unguarded));
    }
    for page in &summary.actionability_results {
        if !page.task.starts_with("actionability/") {
            continue;
        }
        acc.all_tasks.insert(page.task.clone());
        if !page.verified {
            acc.missed_tasks.insert(page.task.clone());
        }
    }
}

fn summarize_arm(
    arm: &str,
    recs: &[&Layer3TrialRecord],
    playwright_verified: Option<&BTreeSet<String>>,
) -> CollieRowSummary {
    let first_summary = recs.iter().find_map(|r| r.collie_actions.as_ref());
    let guard_mode = first_summary.map_or_else(|| infer_guard_mode_from_arm(arm), |s| s.guard_mode);
    let force_every_action = first_summary.map_or_else(|| guard_mode.force(), |s| s.force);

    let mut acc = CollieArmActionAcc::default();
    let mut peak_memory_bytes = 0_u64;
    let mut same_work_ok = !recs.is_empty();
    let mut action_totals = ActionOutcomeTotals::default();
    let mut forced_dispatch_contract_ok = !recs.is_empty();
    let mut can_win = !recs.is_empty();
    let mut task_outcomes_by_task: BTreeMap<String, ActionTaskOutcome> = BTreeMap::new();
    let mut task_outcome_order: Vec<String> = Vec::new();

    for rec in recs {
        if let Some(peak) = rec.usage.peak_memory_bytes.copied_value() {
            peak_memory_bytes = peak_memory_bytes.max(peak);
        }
        if !rec.same_work_ok {
            same_work_ok = false;
        }
        if let Some(witness) = resolve_trial_action_witness(arm, rec) {
            add_action_totals(&mut action_totals, &witness.totals);
            if !witness.forced_dispatch_contract_ok {
                forced_dispatch_contract_ok = false;
            }
            if !witness.can_win {
                can_win = false;
            }
            merge_task_outcomes(
                &mut task_outcomes_by_task,
                &mut task_outcome_order,
                witness.task_outcomes,
            );
        }
        if let Some(summary) = &rec.collie_actions {
            accumulate_collie_summary(&mut acc, rec, summary);
        }
    }

    let task_outcomes: Vec<ActionTaskOutcome> = task_outcome_order
        .into_iter()
        .filter_map(|task| task_outcomes_by_task.remove(&task))
        .collect();

    let verified_set: BTreeSet<String> = acc
        .all_tasks
        .difference(&acc.missed_tasks)
        .cloned()
        .collect();
    let actionability_pages_ran = acc.all_tasks.len() as u64;
    let actionability_pages_right = verified_set.len() as u64;
    let missed_pages = sort_actionability_tasks(acc.missed_tasks.into_iter().collect());

    let placement = classify_placement(
        arm,
        &acc.all_tasks,
        &verified_set,
        playwright_verified,
        action_totals,
        forced_dispatch_contract_ok,
    );

    CollieRowSummary {
        arm: arm.to_owned(),
        guard_mode,
        force_every_action,
        actions_attempted: acc.actions_attempted,
        actions_succeeded: acc.actions_succeeded,
        wall_ms_per_action: median(&mut acc.wall_per_action),
        cpu_ms_per_action: median(&mut acc.cpu_per_action),
        cdp_commands_per_action: median(&mut acc.cdp_per_action),
        peak_memory_bytes,
        actionability_pages_right,
        actionability_pages_ran,
        missed_pages,
        provenance_unguarded_actions: acc.provenance_sum,
        same_work_ok,
        action_totals,
        forced_dispatch_contract_ok,
        can_win: can_win && same_work_ok,
        task_outcomes,
        placement,
    }
}

fn infer_guard_mode_from_arm(arm: &str) -> CollieGuardMode {
    if arm.ends_with("-guard-off") {
        CollieGuardMode::GuardOff
    } else {
        CollieGuardMode::GuardOn
    }
}

fn classify_placement(
    arm: &str,
    ran_pages: &BTreeSet<String>,
    verified_pages: &BTreeSet<String>,
    playwright_verified: Option<&BTreeSet<String>>,
    action_totals: ActionOutcomeTotals,
    forced_dispatch_contract_ok: bool,
) -> CollieRowPlacement {
    if arm == COLLIE_GUARD_ON_ARM {
        return CollieRowPlacement::GuardOn;
    }
    if arm == COLLIE_GUARD_OFF_ARM {
        let missed = playwright_verified.map_or_else(Vec::new, |pw| {
            sort_actionability_tasks(pw.difference(verified_pages).cloned().collect())
        });
        return CollieRowPlacement::GuardOff {
            missed_pages: missed,
        };
    }
    if !forced_dispatch_contract_ok {
        return CollieRowPlacement::NotPlaced {
            reason: "forced-dispatch contract violated".to_owned(),
        };
    }
    if action_totals.invalid_observation > 0 {
        return CollieRowPlacement::NotPlaced {
            reason: format!(
                "{} invalid site oracle observation(s)",
                action_totals.invalid_observation
            ),
        };
    }
    if ran_pages.is_empty() {
        return CollieRowPlacement::NotPlaced {
            reason: "no actionability pages ran".to_owned(),
        };
    }
    let Some(pw) = playwright_verified else {
        return CollieRowPlacement::NotPlaced {
            reason: "Playwright default row did not run in this axis cell".to_owned(),
        };
    };
    if pw.is_empty() {
        return CollieRowPlacement::NotPlaced {
            reason: "Playwright default row verified zero actionability pages".to_owned(),
        };
    }
    let missed: Vec<String> =
        sort_actionability_tasks(pw.difference(verified_pages).cloned().collect());
    if missed.is_empty() && action_totals.forced_dispatch_without_intended_effect == 0 {
        CollieRowPlacement::GuardOn
    } else {
        CollieRowPlacement::GuardOff {
            missed_pages: missed,
        }
    }
}

fn sort_actionability_tasks(mut tasks: Vec<String>) -> Vec<String> {
    tasks.sort_by_key(|t| {
        let num = t
            .rsplit_once('/')
            .and_then(|(_, n)| n.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        (num, t.clone())
    });
    tasks
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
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

fn compute_guard_gap(rows: &[CollieRowSummary]) -> Option<CollieGuardGap> {
    let on = rows.iter().find(|r| r.arm == COLLIE_GUARD_ON_ARM)?;
    let off = rows.iter().find(|r| r.arm == COLLIE_GUARD_OFF_ARM)?;
    let on_wall = on.wall_ms_per_action?;
    let off_wall = off.wall_ms_per_action?;
    let on_cpu = on.cpu_ms_per_action.unwrap_or(0.0);
    let off_cpu = off.cpu_ms_per_action.unwrap_or(0.0);
    let delta_wall = on_wall - off_wall;
    let overhead_percent = (off_wall > 0.0).then_some((delta_wall / off_wall) * 100.0);
    let delta_cdp = match (on.cdp_commands_per_action, off.cdp_commands_per_action) {
        (Some(a), Some(b)) => Some(a - b),
        _ => None,
    };

    Some(CollieGuardGap {
        guard_on_wall_ms_per_action: on_wall,
        guard_off_wall_ms_per_action: off_wall,
        delta_wall_ms_per_action: delta_wall,
        overhead_percent,
        guard_on_cpu_ms_per_action: on_cpu,
        guard_off_cpu_ms_per_action: off_cpu,
        delta_cpu_ms_per_action: on_cpu - off_cpu,
        delta_cdp_commands_per_action: delta_cdp,
    })
}

fn build_price_table(
    guard_gap: Option<&CollieGuardGap>,
    primary_cell_label: &str,
    page_load: Option<&PageLoadControlReadings>,
) -> Vec<ColliePriceRow> {
    let guard_source =
        format!("#2440 Collie scenario ({primary_cell_label}, Guard-on minus Guard-off)");
    let guard_row = match guard_gap {
        Some(gap) => ColliePriceRow {
            control: "Guard".to_owned(),
            source: guard_source,
            unit: "ms/action".to_owned(),
            delta_wall_ms: Some(gap.delta_wall_ms_per_action),
            delta_cpu_ms: Some(gap.delta_cpu_ms_per_action),
            status: "measured".to_owned(),
            note: "Collie Guard-on minus Collie Guard-off (`force: true` on every action)"
                .to_owned(),
        },
        None => ColliePriceRow {
            control: "Guard".to_owned(),
            source: guard_source,
            unit: "ms/action".to_owned(),
            delta_wall_ms: None,
            delta_cpu_ms: None,
            status: "not_measured_in_run".to_owned(),
            note: "Requires both `collie` and `collie-guard-off` rows in the Collie scenario"
                .to_owned(),
        },
    };

    let interception_row = match page_load.and_then(|p| p.interception_delta_wall_ms) {
        Some(wall) => ColliePriceRow {
            control: "Interception".to_owned(),
            source: "#2319 page-load cell (/plain)".to_owned(),
            unit: "ms/page-load".to_owned(),
            delta_wall_ms: Some(wall),
            delta_cpu_ms: page_load.and_then(|p| p.interception_delta_cpu_ms),
            status: "measured".to_owned(),
            note: page_load
                .and_then(|p| p.interception_note.clone())
                .unwrap_or_else(|| "from #2319 page-load cell (/plain)".to_owned()),
        },
        None => ColliePriceRow {
            control: "Interception".to_owned(),
            source: "#2319 page-load cell (/plain)".to_owned(),
            unit: "ms/page-load".to_owned(),
            delta_wall_ms: None,
            delta_cpu_ms: None,
            status: "not_measured_in_run".to_owned(),
            note: "Populated from #2319 page-load cell (`just bench ablation --product collie`)"
                .to_owned(),
        },
    };

    let egress_row = match page_load.and_then(|p| p.egress_relay_delta_wall_ms) {
        Some(wall) => ColliePriceRow {
            control: "Egress relay".to_owned(),
            source: "#2319 page-load cell (/plain)".to_owned(),
            unit: "ms/page-load".to_owned(),
            delta_wall_ms: Some(wall),
            delta_cpu_ms: page_load.and_then(|p| p.egress_relay_delta_cpu_ms),
            status: "measured".to_owned(),
            note: page_load
                .and_then(|p| p.egress_relay_note.clone())
                .unwrap_or_else(|| "from #2319 page-load cell (/plain)".to_owned()),
        },
        None => ColliePriceRow {
            control: "Egress relay".to_owned(),
            source: "#2319 page-load cell (/plain)".to_owned(),
            unit: "ms/page-load".to_owned(),
            delta_wall_ms: None,
            delta_cpu_ms: None,
            status: "not_measured_in_run".to_owned(),
            note: "Populated from #2319 page-load cell (`just bench ablation --product collie`)"
                .to_owned(),
        },
    };

    vec![guard_row, interception_row, egress_row]
}

fn build_guard_on_target(rows: &[CollieRowSummary]) -> CollieTargetReading {
    let collie_wall = rows
        .iter()
        .find(|r| r.arm == COLLIE_GUARD_ON_ARM)
        .and_then(|r| r.wall_ms_per_action);
    let pw = rows.iter().find(|r| r.arm == PLAYWRIGHT_GUARD_ON_ARM);
    let target_wall = pw.and_then(|r| r.wall_ms_per_action);
    let gap = match (collie_wall, target_wall) {
        (Some(c), Some(t)) => Some(c - t),
        _ => None,
    };

    CollieTargetReading {
        collie_row: COLLIE_GUARD_ON_ARM.to_owned(),
        target_tool: pw.map(|r| r.arm.clone()),
        target_rule: "ADR 0019 target: Collie (Guard on) read against Playwright default (`playwright`)".to_owned(),
        collie_wall_ms_per_action: collie_wall,
        target_wall_ms_per_action: target_wall,
        gap_ms_per_action: gap,
        blocks: false,
        non_blocking_note: "Non-blocking: the owner closes this target on reading the write-up; a miss blocks nothing and does not by itself reopen ADR 0019.".to_owned(),
    }
}

fn build_guard_off_target(rows: &[CollieRowSummary]) -> CollieTargetReading {
    let collie_wall = rows
        .iter()
        .find(|r| r.arm == COLLIE_GUARD_OFF_ARM)
        .and_then(|r| r.wall_ms_per_action);

    // #2440 Q4/Q5: fastest non-Collie tool that did NOT get right every
    // Proving ground actionability page that Playwright's default row got right.
    let fastest_contender = rows
        .iter()
        .filter(|r| {
            r.arm != COLLIE_GUARD_ON_ARM
                && r.arm != COLLIE_GUARD_OFF_ARM
                && matches!(r.placement, CollieRowPlacement::GuardOff { .. })
                && r.wall_ms_per_action.is_some()
        })
        .min_by(|a, b| {
            let aw = a.wall_ms_per_action.unwrap_or(f64::INFINITY);
            let bw = b.wall_ms_per_action.unwrap_or(f64::INFINITY);
            aw.total_cmp(&bw).then_with(|| a.arm.cmp(&b.arm))
        });

    let target_wall = fastest_contender.and_then(|r| r.wall_ms_per_action);
    let gap = match (collie_wall, target_wall) {
        (Some(c), Some(t)) => Some(c - t),
        _ => None,
    };

    CollieTargetReading {
        collie_row: COLLIE_GUARD_OFF_ARM.to_owned(),
        target_tool: fastest_contender.map(|r| r.arm.clone()),
        target_rule: "Guard-off target (#2440 Q4/Q5): Collie (Guard off, `force: true`) read against the fastest tool whose click does not check (missed >= 1 actionability page that Playwright default got right)".to_owned(),
        collie_wall_ms_per_action: collie_wall,
        target_wall_ms_per_action: target_wall,
        gap_ms_per_action: gap,
        blocks: false,
        non_blocking_note: "Non-blocking: the owner closes this target on reading the write-up; a miss blocks nothing and does not by itself reopen ADR 0019.".to_owned(),
    }
}

impl CollieScenarioReport {
    /// Renders the Collie scenario section in Markdown stratified by
    /// `(compile_axis, guarantee_axis)`: per-cell rows, Guard gap, and
    /// non-blocking targets, plus Collie's headline price table (`#2440`).
    #[must_use]
    pub fn format_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("## Collie Scenario (Guard on vs Guard off)\n\n");

        for cell in &self.cells {
            write_cell_markdown(&mut out, cell);
        }

        out.push_str("### Collie Price Table\n\n");
        out.push_str("| Control | Source | Unit | Δwall | ΔCPU | Status | Notes |\n");
        out.push_str("|---|---|---|---:|---:|---|---|\n");
        for price in &self.price_table {
            let wall = price
                .delta_wall_ms
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+.3}"));
            let cpu = price
                .delta_cpu_ms
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+.3}"));
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} |",
                price.control, price.source, price.unit, wall, cpu, price.status, price.note
            );
        }

        out.push_str(
            "\n- Policy: **neither target blocks** (`blocks = false` for both rows); the owner closes both on reading the write-up, and a miss does not by itself reopen ADR 0019.\n",
        );

        out
    }
}

fn write_cell_markdown(out: &mut String, cell: &CollieCellReport) {
    let _ = writeln!(
        out,
        "### Cell: {} x {}\n",
        cell.compile_axis.label(),
        cell.guarantee_axis.label(),
    );
    out.push_str("| Row | Guard | Force | Wall ms/action | CPU ms/action | CDP cmds/action | Actionability right | Provenance unguarded | Same-work | Placed against |\n");
    out.push_str("|---|---|---|---:|---:|---:|---:|---:|---|---|\n");
    for row in &cell.rows {
        let wall = row
            .wall_ms_per_action
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.3}"));
        let cpu = row
            .cpu_ms_per_action
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.3}"));
        let cdp = row
            .cdp_commands_per_action
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.2}"));
        let prov = row
            .provenance_unguarded_actions
            .map_or_else(|| "-".to_owned(), |v| v.to_string());
        let placed = match &row.placement {
            CollieRowPlacement::GuardOn => "collie (Guard on)".to_owned(),
            CollieRowPlacement::GuardOff { missed_pages } => {
                if missed_pages.is_empty() {
                    "collie-guard-off (Guard off)".to_owned()
                } else {
                    format!("collie-guard-off (missed {})", missed_pages.join(", "))
                }
            }
            CollieRowPlacement::NotPlaced { reason } => format!("unplaced ({reason})"),
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {}/{} | {} | {} | {} |",
            row.arm,
            row.guard_mode.label(),
            row.force_every_action,
            wall,
            cpu,
            cdp,
            row.actionability_pages_right,
            row.actionability_pages_ran,
            prov,
            if row.same_work_ok { "pass" } else { "fail" },
            placed,
        );
    }

    write_action_witness_markdown(out, &cell.rows);

    out.push_str("\n#### Guard Price (Collie Guard-on minus Guard-off per action)\n\n");
    if let Some(gap) = &cell.guard_gap {
        let pct = gap
            .overhead_percent
            .map_or_else(|| "n/a".to_owned(), |p| format!("{p:+.1}%"));
        let _ = writeln!(
            out,
            "- Wall gap per action: `{:+.3} ms/action` (`{:.3} ms` Guard on vs `{:.3} ms` Guard off, `{}`)",
            gap.delta_wall_ms_per_action,
            gap.guard_on_wall_ms_per_action,
            gap.guard_off_wall_ms_per_action,
            pct,
        );
        let _ = writeln!(
            out,
            "- CPU gap per action: `{:+.3} ms/action` (`{:.3} ms` Guard on vs `{:.3} ms` Guard off)",
            gap.delta_cpu_ms_per_action,
            gap.guard_on_cpu_ms_per_action,
            gap.guard_off_cpu_ms_per_action,
        );
        if let Some(cdp_delta) = gap.delta_cdp_commands_per_action {
            let _ = writeln!(
                out,
                "- CDP command gap per action: `{cdp_delta:+.2} cmds/action`"
            );
        }
    } else {
        out.push_str(
            "- Guard gap not computed (requires both `collie` and `collie-guard-off` rows).\n",
        );
    }

    out.push_str("\n#### Targets (Neither Blocks)\n\n");
    write_target_line(out, &cell.guard_on_target);
    write_target_line(out, &cell.guard_off_target);
    out.push('\n');
}

fn write_action_witness_markdown(out: &mut String, rows: &[CollieRowSummary]) {
    out.push_str("\n#### Action Witness Breakdown (`#4779`)\n\n");
    out.push_str("| Arm | Planned | Expected success | Refused duplicate | Refused other | Tool failed | Site-contradicted | Invalid obs | Forced no-effect | Forced contract | Eligible to win |\n");
    out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|\n");
    for row in rows {
        let t = &row.action_totals;
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            row.arm,
            t.planned_tasks,
            t.expected_success_verified,
            t.correctly_refused_persistent_duplicate,
            t.correctly_refused_other,
            t.tool_failed,
            t.reported_success_contradicted_by_site,
            t.invalid_observation,
            t.forced_dispatch_without_intended_effect,
            if row.forced_dispatch_contract_ok {
                "pass"
            } else {
                "fail"
            },
            if row.can_win { "yes" } else { "no" },
        );
    }
}

fn write_target_line(out: &mut String, target: &CollieTargetReading) {
    let tool = target
        .target_tool
        .as_deref()
        .unwrap_or("none (no qualifying contender ran)");
    let gap = target
        .gap_ms_per_action
        .map_or_else(|| "n/a".to_owned(), |g| format!("{g:+.3} ms/action"));
    let _ = writeln!(
        out,
        "- `{}` target read against `{}` (gap: `{gap}`, blocks: `{}`): {}",
        target.collie_row, tool, target.blocks, target.target_rule
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::competitor::LifecycleKind;
    use crate::trial_schema::{InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, PairingKey};
    use crate::types::{NetworkLatencyProfile, ProcessTreeUsage};

    fn make_collie_trial(
        block: u32,
        results: Vec<ActionabilityPageResult>,
        witness: Option<ActionTrialVerdict>,
        failed_reason: Option<String>,
    ) -> Layer3TrialRecord {
        let pages = results.len() as u64;
        let right = results.iter().filter(|r| r.verified).count() as u64;
        Layer3TrialRecord {
            schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "test".to_owned(),
                product_version: "0.0.0".to_owned(),
                commit: "abc".to_owned(),
                run_id: "run-1".to_owned(),
                host_id: "host-1".to_owned(),
                workload_digest: "wl".to_owned(),
                workload_size: Some(pages),
                allocator: None,
                settings_profile: None,
                compile_axis: CompileAxis::Base,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 1,
                block,
                task: "primary".to_owned(),
                arm: COLLIE_GUARD_ON_ARM.to_owned(),
                attempt_id: format!("att-{block}"),
            },
            family: COLLIE_SCENARIO_NAME.to_owned(),
            product: "collie".to_owned(),
            lifecycle: LifecycleKind::Warm,
            network_profile: NetworkLatencyProfile::None,
            window_ms: 100.0,
            wall_ms: 100.0,
            verified_results: right,
            false_success_count: 0,
            same_work_ok: failed_reason.is_none(),
            oracle_ok: failed_reason.is_none(),
            timed_out: false,
            failed_reason,
            usage: ProcessTreeUsage::default(),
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
            collie_actions: Some(CollieActionSummary {
                guard_mode: CollieGuardMode::GuardOn,
                force: false,
                actions_attempted: pages,
                actions_succeeded: right,
                actionability_pages_ran: pages,
                actionability_pages_right: right,
                actionability_results: results,
                provenance_unguarded_actions: Some(0),
                provenance_forced_missing_unguarded: 0,
                cdp_commands: Some(10),
            }),
            delivery_timing: None,
            witness_eligibility: crate::types::WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: witness,
            provenance: None,
            antibot_w8: None,
        }
    }

    fn page_res(
        task: &str,
        tool_succeeded: bool,
        oracle_outcome: &str,
        verified: bool,
    ) -> ActionabilityPageResult {
        ActionabilityPageResult {
            task: task.to_owned(),
            tool_succeeded,
            oracle_outcome: oracle_outcome.to_owned(),
            verified,
            actions_attempted: 1,
            actions_succeeded: u64::from(tool_succeeded),
            tool_error_code: (!tool_succeeded).then(|| "deadline_exceeded".to_owned()),
            oracle_observation_valid: true,
            oracle_observation_error: None,
            oracle_missing_effects: u64::from(!verified),
            oracle_extra_effects: 0,
            oracle_findings: 0,
            initiated_navigation: None,
            navigation_committed: None,
            unique_target_enforced: Some(true),
        }
    }

    #[test]
    fn summarize_arm_preserves_earlier_block_task_failures_across_multi_block_trials() {
        let planned = vec![
            PlannedActionTask::from_task_plan(&collie_actionability_tasks()[0]),
            PlannedActionTask::from_task_plan(&collie_actionability_tasks()[1]),
        ];
        // Block 0: actionability/2 fails with site-contradicted false success.
        let r0_results = vec![
            page_res("actionability/1", true, "verified", true),
            page_res("actionability/2", true, "false_success", false),
        ];
        let w0 = crate::witness::action::evaluate_action_trial(
            &crate::witness::action::ActionTrialInput {
                arm: COLLIE_GUARD_ON_ARM.to_owned(),
                expected_mode: CollieGuardMode::GuardOn,
                planned_tasks: planned.clone(),
                adapter_ok: true,
                summary: Some(CollieActionSummary {
                    guard_mode: CollieGuardMode::GuardOn,
                    force: false,
                    actions_attempted: 2,
                    actions_succeeded: 2,
                    actionability_pages_ran: 2,
                    actionability_pages_right: 1,
                    actionability_results: r0_results.clone(),
                    provenance_unguarded_actions: Some(0),
                    provenance_forced_missing_unguarded: 0,
                    cdp_commands: Some(10),
                }),
                enforce_collie_provenance: true,
            },
        );
        // Block 1: both tasks pass cleanly.
        let r1_results = vec![
            page_res("actionability/1", true, "verified", true),
            page_res("actionability/2", true, "verified", true),
        ];
        let w1 = crate::witness::action::evaluate_action_trial(
            &crate::witness::action::ActionTrialInput {
                arm: COLLIE_GUARD_ON_ARM.to_owned(),
                expected_mode: CollieGuardMode::GuardOn,
                planned_tasks: planned,
                adapter_ok: true,
                summary: Some(CollieActionSummary {
                    guard_mode: CollieGuardMode::GuardOn,
                    force: false,
                    actions_attempted: 2,
                    actions_succeeded: 2,
                    actionability_pages_ran: 2,
                    actionability_pages_right: 2,
                    actionability_results: r1_results.clone(),
                    provenance_unguarded_actions: Some(0),
                    provenance_forced_missing_unguarded: 0,
                    cdp_commands: Some(10),
                }),
                enforce_collie_provenance: true,
            },
        );

        let rec0 = make_collie_trial(0, r0_results, Some(w0), None);
        let rec1 = make_collie_trial(1, r1_results, Some(w1), None);
        let report = build_collie_scenario_report(&[rec0, rec1], None).expect("report");
        let row = &report.cells[0].rows[0];
        assert_eq!(row.action_totals.reported_success_contradicted_by_site, 1);
        let t2 = row
            .task_outcomes
            .iter()
            .find(|o| o.task == "actionability/2")
            .expect("actionability/2 outcome present");
        assert_eq!(
            t2.kind,
            ActionTaskOutcomeKind::ReportedSuccessContradictedBySite,
            "later passing trial must not overwrite earlier block task failure"
        );
    }

    #[test]
    fn fallback_action_witness_uses_canonical_plan_and_real_adapter_ok() {
        // Adapter omits actionability/2 and reports bogus task name while failed_reason is set.
        let bogus_results = vec![
            page_res("actionability/1", true, "verified", true),
            page_res("actionability/999", true, "verified", true),
        ];
        let rec = make_collie_trial(
            0,
            bogus_results,
            None,
            Some("adapter crashed mid-run".to_owned()),
        );
        let witness =
            resolve_trial_action_witness(COLLIE_GUARD_ON_ARM, &rec).expect("fallback witness");
        assert!(!witness.ok, "failed_reason must propagate adapter_ok=false");
        assert!(
            witness
                .task_outcomes
                .iter()
                .any(|o| o.task == "actionability/2"
                    && o.kind == ActionTaskOutcomeKind::InvalidObservation),
            "canonical plan must detect missing actionability/2 instead of trusting adapter results: {:?}",
            witness.task_outcomes
        );
    }
}
