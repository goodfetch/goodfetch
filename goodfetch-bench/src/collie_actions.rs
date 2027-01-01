//! Shared domain types for the Collie actionability scenario (`#2440`):
//! Guard-on and Guard-off modes, Proving ground
//! actionability task plans, adapter action summaries, Provenance `unguarded`
//! auditing, and same-work verification.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::WitnessEligibility;

/// Canonical scenario identifier for the Collie Guard-on / Guard-off comparison.
pub const COLLIE_SCENARIO_NAME: &str = "collie";

/// Arm identifier for Collie with the Guard enabled (`force: false`).
pub const COLLIE_GUARD_ON_ARM: &str = "collie";

/// Arm identifier for Collie with the Guard disabled (`force: true` on every action).
pub const COLLIE_GUARD_OFF_ARM: &str = "collie-guard-off";

/// Arm identifier for Playwright default (`force: false`).
pub const PLAYWRIGHT_GUARD_ON_ARM: &str = "playwright";

/// Playwright requests force on click and fill. A key press has no force option.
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
        force_every_action: false,
        transport: "playwright-api",
    },
];

/// Returns the Guard-on and Guard-off rows for Collie and Playwright.
/// With the Guard off, Collie forces every action over raw JSON-RPC.
/// Playwright sets `force: true` on clicks and fills only. Key presses
/// have no force option.
#[must_use]
pub const fn collie_scenario_rows() -> &'static [CollieRowSpec] {
    &COLLIE_SCENARIO_ROWS
}

/// Expands a competitor participating in the `"collie"` scenario into the
/// `(arm_name, guard_mode)` execution rows scheduled in each paired block.
#[must_use]
pub fn expand_collie_competitor_rows(competitor_name: &str) -> Vec<(String, CollieGuardMode)> {
    let rows = collie_scenario_rows()
        .iter()
        .filter(|row| row.competitor == competitor_name)
        .map(|row| (row.arm.to_owned(), row.guard_mode))
        .collect::<Vec<_>>();
    if rows.is_empty() {
        vec![(competitor_name.to_owned(), CollieGuardMode::GuardOff)]
    } else {
        rows
    }
}

/// Whether the arm uses the Guard or requests direct input where supported.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum CollieGuardMode {
    /// Actionability Guard active (`force: false`).
    #[default]
    GuardOn,
    /// Unguarded dispatch. Collie forces every action and marks it in Provenance.
    /// Playwright forces clicks and fills only. Puppeteer uses direct input.
    GuardOff,
}

impl CollieGuardMode {
    /// The ordinary arm has the manifest name. Competitors without a built-in
    /// row use the same unguarded policy as [`expand_collie_competitor_rows`].
    pub(crate) fn for_arm(arm: &str) -> Self {
        collie_scenario_rows()
            .iter()
            .find(|row| row.arm == arm)
            .map_or(Self::GuardOff, |row| row.guard_mode)
    }

    /// Stable kebab-case label (`"guard-on"` or `"guard-off"`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::GuardOn => "guard-on",
            Self::GuardOff => "guard-off",
        }
    }

    /// Whether the plan requests unguarded input where supported.
    #[must_use]
    pub const fn force(self) -> bool {
        match self {
            Self::GuardOn => false,
            Self::GuardOff => true,
        }
    }
}

/// One action step executed on a Proving ground `actionability/<n>` page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum CollieStep {
    /// Click the element matching `selector`.
    Click {
        /// CSS selector targeting the control.
        selector: String,
    },
    /// Fill `selector` with `value`.
    Fill {
        /// CSS selector targeting the input control.
        selector: String,
        /// Text value to fill.
        value: String,
    },
    /// Press `key` on the element matching `selector`.
    Press {
        /// CSS selector targeting the control.
        selector: String,
        /// Key name (Playwright key spelling, e.g. `"Enter"`, `"e"`).
        key: String,
    },
}

/// One Proving ground `actionability/<n>` page and the steps executed on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionabilityTaskPlan {
    /// Proving ground task ID (e.g. `"actionability/1"`).
    pub task: String,
    /// Ordered steps executed on the page.
    pub steps: Vec<CollieStep>,
}

/// Default per-action timeout in milliseconds for the Collie scenario.
pub const COLLIE_ACTION_TIMEOUT_MS: u64 = 1_000;

/// Canonical click + form Proving ground `actionability/<n>` task plan for the
/// Collie scenario (`#2282`, `#2440`).
///
/// Mirrors the Proving ground actionability pages (13 click pages including
/// `clicks` with 50 counter clicks, plus 6 form pages; `actionability/25`
/// iframe form is excluded because Collie locator actions do not cross frames).
#[must_use]
pub fn collie_actionability_tasks() -> Vec<ActionabilityTaskPlan> {
    let mut tasks = Vec::with_capacity(19);
    for ordinal in [1_u32, 2, 3, 4, 5, 6, 7, 8, 9, 18, 19, 26, 27] {
        tasks.push(ActionabilityTaskPlan {
            task: format!("actionability/{ordinal}"),
            steps: actionability_steps(ordinal),
        });
    }
    for ordinal in [20_u32, 21, 22, 23, 24, 28] {
        tasks.push(ActionabilityTaskPlan {
            task: format!("actionability/{ordinal}"),
            steps: actionability_steps(ordinal),
        });
    }
    tasks
}

/// Compact 5-page smoke subset of [`collie_actionability_tasks`] used by
/// `just bench validate` so conformance checks stay fast while covering normal
/// click, transient overlay, permanent overlay, ambiguous refusal, and a form.
#[must_use]
pub fn collie_smoke_actionability_tasks() -> Vec<ActionabilityTaskPlan> {
    [1_u32, 2, 8, 9, 20]
        .into_iter()
        .map(|ordinal| ActionabilityTaskPlan {
            task: format!("actionability/{ordinal}"),
            steps: actionability_steps(ordinal),
        })
        .collect()
}

fn actionability_steps(ordinal: u32) -> Vec<CollieStep> {
    match ordinal {
        20..=24 => vec![
            CollieStep::Fill {
                selector: "#name".to_owned(),
                value: "Goodfetch".to_owned(),
            },
            CollieStep::Press {
                selector: "#region".to_owned(),
                key: "e".to_owned(),
            },
            CollieStep::Click {
                selector: "#consent".to_owned(),
            },
            CollieStep::Click {
                selector: "#submit".to_owned(),
            },
        ],
        28 => vec![
            CollieStep::Fill {
                selector: "#name".to_owned(),
                value: "Goodfetch".to_owned(),
            },
            CollieStep::Click {
                selector: "#save".to_owned(),
            },
        ],
        26 => vec![
            CollieStep::Click {
                selector: "#counter".to_owned(),
            };
            50
        ],
        _ => vec![CollieStep::Click {
            selector: "#target".to_owned(),
        }],
    }
}

/// Total number of individual actions across `tasks`.
#[must_use]
pub fn total_planned_actions(tasks: &[ActionabilityTaskPlan]) -> u64 {
    tasks.iter().map(|t| t.steps.len() as u64).sum()
}

/// Outcome of one Proving ground `actionability/<n>` probe page during a trial.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionabilityPageResult {
    /// Proving ground task ID (e.g. `"actionability/1"`).
    pub task: String,
    /// Whether every step on the page completed without raising an error.
    pub tool_succeeded: bool,
    /// Oracle verdict string returned by Proving ground `POST /oracle`
    /// (e.g. `"verified"`, `"failed"`, `"false_success"`, `"incomplete"`).
    pub oracle_outcome: String,
    /// Whether the Proving ground oracle judged the page right (`oracle_outcome == "verified"`).
    pub verified: bool,
    /// Actions attempted on this page.
    pub actions_attempted: u64,
    /// Actions that completed without error on this page.
    pub actions_succeeded: u64,
    /// Structured error code reported by the tool when `tool_succeeded == false`
    /// (e.g. `"target_not_unique"`, `"deadline_exceeded"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_error_code: Option<String>,
    /// Whether the independent Proving ground oracle observation succeeded and
    /// returned a structurally valid verdict (`false` classifies the task as
    /// [`ActionTaskOutcomeKind::InvalidObservation`], never [`ActionTaskOutcomeKind::ToolFailed`]).
    #[serde(default)]
    pub oracle_observation_valid: bool,
    /// Diagnostic explanation when `oracle_observation_valid == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_observation_error: Option<String>,
    /// Count of expected Effects reported missing by the Proving ground oracle.
    #[serde(default)]
    pub oracle_missing_effects: u64,
    /// Count of unexpected/extra Effects reported by the Proving ground oracle.
    #[serde(default)]
    pub oracle_extra_effects: u64,
    /// Count of site findings reported by the Proving ground oracle.
    #[serde(default)]
    pub oracle_findings: u64,
    /// Whether an action on this page initiated a navigation (`#4779`, ADR 0085).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiated_navigation: Option<bool>,
    /// Whether any initiated navigation committed before the action returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigation_committed: Option<bool>,
    /// Explicit unique-target contract observation (`Some(false)` indicates a
    /// non-unique dispatch that violates ADR 0085 strictness).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_target_enforced: Option<bool>,
}

/// Expected site contract for one planned actionability task (`#4779`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionTaskExpectation {
    /// The site expects one or more verified Effects and tool success.
    ExpectedSuccess,
    /// The site expects refusal (no Effect carried out and tool failure).
    ExpectedRefusal,
    /// Persistent ambiguous/duplicate target (`actionability/9`) that even
    /// forced dispatch (`force: true`) MUST refuse (`target_not_unique`, ADR 0085).
    ExpectedPersistentDuplicateRefusal,
}

/// Returns the canonical site expectation for a built-in Proving ground
/// `actionability/<n>` task ID (`proving-ground/pages/actionability.toml`).
#[must_use]
pub fn canonical_actionability_expectation(task: &str) -> Option<ActionTaskExpectation> {
    let ordinal = task.strip_prefix("actionability/")?.parse::<u32>().ok()?;
    match ordinal {
        9 => Some(ActionTaskExpectation::ExpectedPersistentDuplicateRefusal),
        7 | 8 | 19 => Some(ActionTaskExpectation::ExpectedRefusal),
        1..=6 | 10..=18 | 20..=35 => Some(ActionTaskExpectation::ExpectedSuccess),
        _ => None,
    }
}

/// One planned task evaluated by the independent action witness (`#4779`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedActionTask {
    /// Proving ground or fixture task ID (e.g. `"actionability/9"`).
    pub task: String,
    /// Independent site expectation for this task.
    pub expectation: ActionTaskExpectation,
    /// Whether an action in this task initiates a navigation that MUST commit
    /// before the action returns (ADR 0085).
    #[serde(default)]
    pub requires_navigation_commitment: bool,
}

impl PlannedActionTask {
    /// Builds a [`PlannedActionTask`] from an [`ActionabilityTaskPlan`] using
    /// the canonical Proving ground expectation (defaulting unknown custom IDs
    /// to [`ActionTaskExpectation::ExpectedSuccess`]).
    #[must_use]
    pub fn from_task_plan(plan: &ActionabilityTaskPlan) -> Self {
        Self {
            task: plan.task.clone(),
            expectation: canonical_actionability_expectation(&plan.task)
                .unwrap_or(ActionTaskExpectation::ExpectedSuccess),
            requires_navigation_commitment: false,
        }
    }
}

/// The three non-negotiable guarantees that even forced dispatch (`force: true`)
/// MUST preserve (`#4779`, ADRs 0023 & 0085).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForcedDispatchGuarantee {
    /// Forced dispatch still requires one unique target (`target_not_unique` on
    /// persistent duplicates such as `actionability/9`).
    UniqueTarget,
    /// Any navigation initiated by a forced action must commit before returning.
    InitiatedNavigationCommitted,
    /// Every forced action must be marked `"unguarded": true` in Provenance.
    UnguardedMark,
}

impl ForcedDispatchGuarantee {
    /// Stable snake-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::UniqueTarget => "unique_target",
            Self::InitiatedNavigationCommitted => "initiated_navigation_committed",
            Self::UnguardedMark => "unguarded_mark",
        }
    }
}

/// One recorded violation of a forced-dispatch guarantee, preserving the
/// responsible arm (`#4779`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForcedDispatchViolation {
    /// Responsible arm identifier (e.g. `"collie-guard-off"`).
    pub arm: String,
    /// Task where the violation occurred (`None` for trial-wide Provenance checks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Guarantee that was removed or violated.
    pub guarantee: ForcedDispatchGuarantee,
    /// Actionable diagnostic detail.
    pub detail: String,
}

/// What the tool itself replied for one task, kept strictly separate from the
/// independent site oracle verdict (`#4779`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum ToolActionReply {
    /// The tool reported success for every step of the task.
    Succeeded,
    /// The tool refused or failed at least one step of the task.
    Refused {
        /// Optional structured error code reported by the tool.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
    },
    /// No valid observation was captured for this planned task.
    Unobserved,
}

/// Mutually exclusive per-task outcome produced by the independent action witness (`#4779`).
///
/// Every planned task maps to exactly one variant so per-outcome totals always
/// reconcile to `planned_tasks.len()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionTaskOutcomeKind {
    /// Expected-success task where the tool succeeded and the site verified all expected Effects.
    ExpectedSuccessVerified,
    /// Persistent-duplicate refusal task (`actionability/9`) correctly refused with zero Effects.
    CorrectlyRefusedPersistentDuplicate,
    /// Non-duplicate refusal task (`actionability/7`, `8`, `19`, etc.) correctly refused with zero Effects.
    CorrectlyRefusedOther,
    /// Task where the tool reported failure (did not falsely claim success) and the task was not verified.
    ToolFailed,
    /// Task where the tool reported success yet the site contradicted it (missing/extra Effects,
    /// forced dispatch with no intended effect, or unrefused refusal task).
    ReportedSuccessContradictedBySite,
    /// Missing, duplicated, malformed, or internally contradictory witness observation —
    /// strictly separate from [`Self::ToolFailed`].
    InvalidObservation,
}

impl ActionTaskOutcomeKind {
    /// Stable snake-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ExpectedSuccessVerified => "expected_success_verified",
            Self::CorrectlyRefusedPersistentDuplicate => "correctly_refused_persistent_duplicate",
            Self::CorrectlyRefusedOther => "correctly_refused_other",
            Self::ToolFailed => "tool_failed",
            Self::ReportedSuccessContradictedBySite => "reported_success_contradicted_by_site",
            Self::InvalidObservation => "invalid_observation",
        }
    }

    /// Whether this outcome is a site-verified task outcome (either an expected
    /// success or a clean expected refusal).
    #[must_use]
    pub const fn is_verified(self) -> bool {
        matches!(
            self,
            Self::ExpectedSuccessVerified
                | Self::CorrectlyRefusedPersistentDuplicate
                | Self::CorrectlyRefusedOther
        )
    }
}

/// Per-task outcome produced by the independent action witness for release and
/// comparison reviews (`#4779`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "serializable JSON witness record exposes independent boolean flags (intended_effect_verified, forced_dispatch, forced_dispatch_no_intended_effect, can_win_task)"
)]
pub struct ActionTaskOutcome {
    /// Task ID (e.g. `"actionability/9"`).
    pub task: String,
    /// Arm responsible for this task's execution and outcome.
    pub arm: String,
    /// Independent site expectation for this task.
    pub expectation: ActionTaskExpectation,
    /// Classified mutually exclusive outcome kind.
    pub kind: ActionTaskOutcomeKind,
    /// Tool's own reply, kept separate from the independent site verdict.
    pub tool_reply: ToolActionReply,
    /// Raw site oracle verdict when observed (`"verified"`, `"failed"`, `"false_success"`, `"incomplete"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_oracle_outcome: Option<String>,
    /// `true` iff this task expected an Effect and the site verified that intended Effect.
    pub intended_effect_verified: bool,
    /// Whether this task executed under forced dispatch (`force: true`).
    pub forced_dispatch: bool,
    /// `true` when forced dispatch replied success without an intended verified Effect.
    pub forced_dispatch_no_intended_effect: bool,
    /// `true` iff this arm is eligible to win this task (`false` for any forced
    /// dispatch with no intended effect, any non-verified outcome, or any
    /// forced-dispatch contract violation).
    pub can_win_task: bool,
    /// Forced-dispatch contract violations detected on this task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forced_violations: Vec<ForcedDispatchViolation>,
    /// Optional human-readable diagnostic explaining failure or invalid observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Reconciled per-outcome totals across every planned task in one trial (`#4779`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionOutcomeTotals {
    /// Total planned tasks in the trial plan.
    pub planned_tasks: u64,
    /// Tasks with [`ActionTaskOutcomeKind::ExpectedSuccessVerified`].
    pub expected_success_verified: u64,
    /// Tasks with [`ActionTaskOutcomeKind::CorrectlyRefusedPersistentDuplicate`].
    pub correctly_refused_persistent_duplicate: u64,
    /// Tasks with [`ActionTaskOutcomeKind::CorrectlyRefusedOther`].
    pub correctly_refused_other: u64,
    /// Tasks with [`ActionTaskOutcomeKind::ToolFailed`].
    pub tool_failed: u64,
    /// Tasks with [`ActionTaskOutcomeKind::ReportedSuccessContradictedBySite`].
    pub reported_success_contradicted_by_site: u64,
    /// Tasks with [`ActionTaskOutcomeKind::InvalidObservation`].
    pub invalid_observation: u64,
    /// Subset of tasks where forced dispatch replied success with no intended Effect.
    pub forced_dispatch_without_intended_effect: u64,
}

impl ActionOutcomeTotals {
    /// Sum of the six mutually exclusive per-task outcome buckets.
    #[must_use]
    pub const fn accounted_tasks(&self) -> u64 {
        self.expected_success_verified
            + self.correctly_refused_persistent_duplicate
            + self.correctly_refused_other
            + self.tool_failed
            + self.reported_success_contradicted_by_site
            + self.invalid_observation
    }

    /// `true` iff every planned task is accounted for exactly once.
    #[must_use]
    pub const fn reconciles_to_plan(&self) -> bool {
        self.accounted_tasks() == self.planned_tasks
    }

    /// Total site-verified tasks (expected successes plus clean expected refusals).
    #[must_use]
    pub const fn total_verified(&self) -> u64 {
        self.expected_success_verified
            + self.correctly_refused_persistent_duplicate
            + self.correctly_refused_other
    }
}

/// Complete per-trial verdict produced by the independent action witness (`#4779`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "serializable JSON trial verdict exposes independent status flags (ok, same_work_ok, forced_dispatch_contract_ok, can_win, provenance_unguarded_checked)"
)]
pub struct ActionTrialVerdict {
    /// Responsible arm identifier (e.g. `"collie"`, `"collie-guard-off"`, `"playwright"`).
    pub arm: String,
    /// Expected Guard mode for this trial.
    pub guard_mode: CollieGuardMode,
    /// `true` iff every planned task verified cleanly, the forced-dispatch
    /// contract held, observations were valid, and the adapter succeeded.
    pub ok: bool,
    /// `true` iff the trial satisfied same-work structural checks, valid
    /// observations, and every applicable forced-dispatch guarantee.
    pub same_work_ok: bool,
    /// `true` iff all applicable forced-dispatch guarantees (`UniqueTarget`,
    /// `InitiatedNavigationCommitted`, `UnguardedMark`) held.
    pub forced_dispatch_contract_ok: bool,
    /// `true` iff this arm is eligible to win the comparison (`false` whenever
    /// any forced dispatch lacked an intended effect, any task failed or was
    /// contradicted by the site, any observation was invalid, or any guarantee failed).
    pub can_win: bool,
    /// Witness eligibility status.
    pub eligibility: WitnessEligibility,
    /// Reconciled totals across every planned task.
    pub totals: ActionOutcomeTotals,
    /// Per-task outcomes in deterministic planned task order.
    pub task_outcomes: Vec<ActionTaskOutcome>,
    /// Task IDs reported by the adapter that were not in the planned task list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexpected_tasks: Vec<String>,
    /// Planned task IDs reported more than once by the adapter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicate_tasks: Vec<String>,
    /// All forced-dispatch contract violations (both per-task and trial-level).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forced_violations: Vec<ForcedDispatchViolation>,
    /// Whether Collie Provenance `unguarded` marks were audited for this trial.
    pub provenance_unguarded_checked: bool,
    /// Actionable failure reason when `!ok` or `!same_work_ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

/// Structured Collie actionability & Guard telemetry emitted by an adapter in
/// [`crate::adapter::AdapterTrialOutput`] and persisted onto
/// [`crate::trial_schema::Layer3TrialRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollieActionSummary {
    /// Active guard mode (`guard-on` or `guard-off`).
    pub guard_mode: CollieGuardMode,
    /// Whether the adapter reports unguarded input where supported. The
    /// separate `force_every_action` placement requires Collie Provenance.
    pub force: bool,
    /// Total locator actions attempted across all pages in the trial.
    pub actions_attempted: u64,
    /// Total locator actions that completed without raising an error.
    pub actions_succeeded: u64,
    /// Total Proving ground `actionability/*` pages executed in the trial.
    pub actionability_pages_ran: u64,
    /// Count of `actionability/*` pages judged `verified` by the Proving ground oracle.
    pub actionability_pages_right: u64,
    /// Per-page oracle outcomes in deterministic execution order.
    #[serde(default)]
    pub actionability_results: Vec<ActionabilityPageResult>,
    /// For Collie trials: count of `action == "forced_action"` Provenance entries
    /// carrying `unguarded == true`, read from the Run's `provenance.jsonl`
    /// (`None` for external competitors that do not write Goodfetch Provenance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_unguarded_actions: Option<u64>,
    /// For Collie trials: count of `action == "forced_action"` Provenance entries
    /// that were missing `"unguarded": true` (must be `0`).
    #[serde(default)]
    pub provenance_forced_missing_unguarded: u64,
    /// Optional total CDP commands counted during the trial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_commands: Option<u64>,
}

/// Result of auditing a Run's `provenance.jsonl` entries for forced unguarded actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceGuardAudit {
    /// Count of `"action": "forced_action"` entries with `"unguarded": true`.
    pub forced_unguarded_actions: u64,
    /// Count of `"action": "forced_action"` entries lacking `"unguarded": true`.
    pub forced_missing_unguarded_mark: u64,
    /// Total Provenance entries inspected.
    pub total_entries: usize,
}

/// Audits parsed Goodfetch Run Provenance entries (`provenance.jsonl`) for
/// forced-action `unguarded: true` marks (`#2440`, ADRs 0023 and 0085).
#[must_use]
pub fn audit_provenance_unguarded(entries: &[Value]) -> ProvenanceGuardAudit {
    let mut forced_unguarded_actions = 0_u64;
    let mut forced_missing_unguarded_mark = 0_u64;

    for entry in entries {
        if entry.get("action").and_then(Value::as_str) == Some("forced_action") {
            if entry.get("unguarded").and_then(Value::as_bool) == Some(true) {
                forced_unguarded_actions = forced_unguarded_actions.saturating_add(1);
            } else {
                forced_missing_unguarded_mark = forced_missing_unguarded_mark.saturating_add(1);
            }
        }
    }

    ProvenanceGuardAudit {
        forced_unguarded_actions,
        forced_missing_unguarded_mark,
        total_entries: entries.len(),
    }
}

/// Outcome of the Collie scenario same-work verification, including the
/// Provenance `unguarded` mark check (`#2440` AC 3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollieSameWorkVerdict {
    /// Whether the trial passed same-work and Provenance checks.
    pub ok: bool,
    /// Human-readable reason when `ok == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether Goodfetch Provenance `unguarded` marks were checked for this trial.
    pub provenance_unguarded_checked: bool,
}

/// Verifies the Collie scenario same-work contract for one trial.
///
/// For every arm:
/// - All `expected_pages` actionability probe pages must have been executed.
/// - At least one action must have been attempted (`actions_attempted > 0`).
/// - The reported `guard_mode` and `force` flag must match `expected_mode`.
///
/// For Collie arms (`arm == "collie"` or `arm == "collie-guard-off"`):
/// - **Guard-off (`CollieGuardMode::GuardOff`):** every completed Guard-off
///   action MUST be marked `"unguarded": true` in Goodfetch Provenance
///   (`provenance_unguarded_actions >= actions_succeeded`, `actions_succeeded > 0`,
///   and `provenance_forced_missing_unguarded == 0`). Missing Provenance or
///   unmarked forced actions fail `same_work_ok`.
/// - **Guard-on (`CollieGuardMode::GuardOn`):** zero actions may be marked as
///   forced/unguarded in Provenance (`provenance_unguarded_actions == Some(0)`
///   and `provenance_forced_missing_unguarded == 0`).
#[must_use]
pub fn verify_collie_same_work(
    arm: &str,
    expected_mode: CollieGuardMode,
    expected_pages: u64,
    summary: &CollieActionSummary,
) -> CollieSameWorkVerdict {
    let is_collie_arm = matches!(arm, "collie" | "collie-guard-off");

    if summary.guard_mode != expected_mode || summary.force != expected_mode.force() {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie same-work failed for `{arm}`: expected guard_mode={} (force={}), got {} (force={})",
                expected_mode.label(),
                expected_mode.force(),
                summary.guard_mode.label(),
                summary.force
            )),
            provenance_unguarded_checked: is_collie_arm,
        };
    }

    if summary.actionability_pages_ran < expected_pages {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie same-work failed for `{arm}`: ran {}/{} actionability pages",
                summary.actionability_pages_ran, expected_pages
            )),
            provenance_unguarded_checked: is_collie_arm,
        };
    }

    if summary.actions_attempted == 0 {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie same-work failed for `{arm}`: zero actions attempted"
            )),
            provenance_unguarded_checked: is_collie_arm,
        };
    }

    if summary.actions_succeeded == 0 {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie same-work failed for `{arm}`: zero actions succeeded (attempted={})",
                summary.actions_attempted
            )),
            provenance_unguarded_checked: is_collie_arm,
        };
    }

    if !summary.actionability_results.is_empty() && summary.actionability_pages_right == 0 {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie same-work failed for `{arm}`: 0/{} actionability pages verified",
                summary.actionability_results.len()
            )),
            provenance_unguarded_checked: is_collie_arm,
        };
    }

    if !is_collie_arm {
        return CollieSameWorkVerdict {
            ok: true,
            reason: None,
            provenance_unguarded_checked: false,
        };
    }

    verify_collie_provenance_same_work(arm, expected_mode, summary)
}

fn verify_collie_provenance_same_work(
    arm: &str,
    expected_mode: CollieGuardMode,
    summary: &CollieActionSummary,
) -> CollieSameWorkVerdict {
    if summary.provenance_forced_missing_unguarded > 0 {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie Provenance same-work failed for `{arm}`: {} forced_action entry/entries lacked `unguarded: true`",
                summary.provenance_forced_missing_unguarded
            )),
            provenance_unguarded_checked: true,
        };
    }

    let Some(unguarded_count) = summary.provenance_unguarded_actions else {
        return CollieSameWorkVerdict {
            ok: false,
            reason: Some(format!(
                "collie Provenance same-work failed for `{arm}`: Provenance unguarded audit count was not reported"
            )),
            provenance_unguarded_checked: true,
        };
    };

    match expected_mode {
        CollieGuardMode::GuardOff => {
            if unguarded_count < summary.actions_succeeded {
                return CollieSameWorkVerdict {
                    ok: false,
                    reason: Some(format!(
                        "collie Guard-off Provenance same-work failed for `{arm}`: only {unguarded_count}/{} completed actions were marked `unguarded: true` in Provenance",
                        summary.actions_succeeded
                    )),
                    provenance_unguarded_checked: true,
                };
            }
        }
        CollieGuardMode::GuardOn => {
            if unguarded_count > 0 {
                return CollieSameWorkVerdict {
                    ok: false,
                    reason: Some(format!(
                        "collie Guard-on Provenance same-work failed for `{arm}`: expected 0 forced unguarded actions, found {unguarded_count}"
                    )),
                    provenance_unguarded_checked: true,
                };
            }
        }
    }

    CollieSameWorkVerdict {
        ok: true,
        reason: None,
        provenance_unguarded_checked: true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn oracle_observation_valid_defaults_fail_closed_when_omitted() {
        let raw = json!({
            "task": "actionability/1",
            "tool_succeeded": true,
            "oracle_outcome": "verified",
            "verified": true,
            "actions_attempted": 1,
            "actions_succeeded": 1
        });
        let parsed: ActionabilityPageResult =
            serde_json::from_value(raw).expect("actionability result parses");
        assert!(
            !parsed.oracle_observation_valid,
            "omitted oracle_observation_valid must deserialize fail-closed as false"
        );
    }

    #[test]
    fn verify_collie_same_work_rejects_external_adapter_with_zero_succeeded_or_zero_verified() {
        let all_failed = CollieActionSummary {
            guard_mode: CollieGuardMode::GuardOff,
            force: true,
            actions_attempted: 5,
            actions_succeeded: 0,
            actionability_pages_ran: 5,
            actionability_pages_right: 0,
            actionability_results: (0..5)
                .map(|i| ActionabilityPageResult {
                    task: format!("actionability/{}", [1, 2, 8, 9, 20][i]),
                    tool_succeeded: false,
                    oracle_outcome: "failed".to_owned(),
                    verified: false,
                    actions_attempted: 1,
                    actions_succeeded: 0,
                    tool_error_code: Some("action_error".to_owned()),
                    oracle_observation_valid: true,
                    oracle_observation_error: None,
                    oracle_missing_effects: 1,
                    oracle_extra_effects: 0,
                    oracle_findings: 0,
                    initiated_navigation: None,
                    navigation_committed: None,
                    unique_target_enforced: None,
                })
                .collect(),
            provenance_unguarded_actions: None,
            provenance_forced_missing_unguarded: 0,
            cdp_commands: None,
        };
        let verdict = verify_collie_same_work(
            "puppeteer-stagehand",
            CollieGuardMode::GuardOff,
            5,
            &all_failed,
        );
        assert!(
            !verdict.ok,
            "0/5 failing external adapter must fail verify_collie_same_work"
        );

        let all_false_success = CollieActionSummary {
            actions_succeeded: 5,
            actionability_pages_right: 0,
            actionability_results: [1, 2, 8, 9, 20]
                .into_iter()
                .map(|n| ActionabilityPageResult {
                    task: format!("actionability/{n}"),
                    tool_succeeded: true,
                    oracle_outcome: "false_success".to_owned(),
                    verified: false,
                    actions_attempted: 1,
                    actions_succeeded: 1,
                    tool_error_code: None,
                    oracle_observation_valid: true,
                    oracle_observation_error: None,
                    oracle_missing_effects: 1,
                    oracle_extra_effects: 0,
                    oracle_findings: 1,
                    initiated_navigation: None,
                    navigation_committed: None,
                    unique_target_enforced: None,
                })
                .collect(),
            ..all_failed
        };
        let fs_verdict = verify_collie_same_work(
            "puppeteer-stagehand",
            CollieGuardMode::GuardOff,
            5,
            &all_false_success,
        );
        assert!(
            !fs_verdict.ok,
            "0/5 verified (all false_success) external adapter must fail verify_collie_same_work"
        );
    }
}
