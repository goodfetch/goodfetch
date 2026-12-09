//! Shared domain types for the Collie actionability scenario (`#2440`):
//! Guard-on vs Guard-off (`force` on every action) mode, Proving ground
//! actionability task plans, adapter action summaries, Provenance `unguarded`
//! auditing, and same-work verification.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Whether a Collie or Playwright row runs with the actionability Guard enabled
/// (`GuardOn`) or disabled via `force` on every action (`GuardOff`, `#2440`).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum CollieGuardMode {
    /// Actionability Guard active (`force: false`).
    #[default]
    GuardOn,
    /// Actionability Guard disabled (`force: true` on every action, marked
    /// unguarded in Provenance for Collie).
    GuardOff,
}

impl CollieGuardMode {
    /// Stable kebab-case label (`"guard-on"` or `"guard-off"`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::GuardOn => "guard-on",
            Self::GuardOff => "guard-off",
        }
    }

    /// Whether every locator action carries `force: true`.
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
    /// (e.g. `"verified"`, `"failed"`, `"false_success"`).
    pub oracle_outcome: String,
    /// Whether the Proving ground oracle judged the page right (`oracle_outcome == "verified"`).
    pub verified: bool,
    /// Actions attempted on this page.
    pub actions_attempted: u64,
    /// Actions that completed without error on this page.
    pub actions_succeeded: u64,
}

/// Structured Collie actionability & Guard telemetry emitted by an adapter in
/// [`crate::adapter::AdapterTrialOutput`] and persisted onto
/// [`crate::trial_schema::Layer3TrialRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollieActionSummary {
    /// Active guard mode (`guard-on` or `guard-off`).
    pub guard_mode: CollieGuardMode,
    /// Whether `force: true` was passed on every action.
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

    if !is_collie_arm {
        return CollieSameWorkVerdict {
            ok: true,
            reason: None,
            provenance_unguarded_checked: false,
        };
    }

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
            if summary.actions_succeeded == 0 {
                return CollieSameWorkVerdict {
                    ok: false,
                    reason: Some(format!(
                        "collie Guard-off same-work failed for `{arm}`: zero Guard-off actions succeeded"
                    )),
                    provenance_unguarded_checked: true,
                };
            }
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
