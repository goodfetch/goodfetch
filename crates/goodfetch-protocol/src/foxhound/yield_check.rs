//! Minimum useful-document yield settings, report fields, and typed
//! comparison inputs for Foxhound crawls (spec #4752, issues #4846 and #4847;
//! ADRs 0029, 0054, 0093, 0102 and 0139).

use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{
    Authority, Entries, ProtocolVersion, Setting, SharedType, SharedTypeValue, ValueKind,
};
use crate::point_in_time::PointInTime;
use crate::run::{Completeness, Lifecycle, Verdict};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

fn null() -> Value {
    Value::Null
}

fn records_output() -> Value {
    json!("records")
}

fn committed_eligibility() -> Value {
    json!("committed")
}

fn canonical_normalization() -> Value {
    json!("canonical")
}

/// Allowed values of `crawl.yield.normalize_url`.
pub const YIELD_NORMALIZE_URL_CHOICES: &[&str] = &["canonical", "strip_query", "exact"];

/// Verdict reason code when a crawl's proven useful documents fall below
/// `crawl.yield.min_documents` (`rejected`).
pub const YIELD_SHORTFALL: &str = "yield_shortfall";

/// Verdict reason code when `crawl.yield.min_documents` is declared but yield
/// evidence is unavailable or a required report component failed (`needs_review`
/// unless another check already rejected).
pub const YIELD_EVIDENCE_UNAVAILABLE: &str = "yield_evidence_unavailable";

/// Completeness reason code when one or more admitted discovery sources
/// (sitemap, nested sitemap, or syndication feed) definitively failed to fetch
/// or parse (`incomplete`, counted once per affected source).
pub const SOURCE_FAILED: &str = "source_failed";

/// Verdict reason code when a report component could not be read (`needs_review`
/// unless another check already rejected; spec #4752, #4846).
pub const REPORT_PART_FAILED: &str = "report_part_failed";

/// Upper bound on identity digests carried in [`YieldReport::identities`] for
/// cross-Partition union aggregation (STYLE.md / ADR 0040 collection bound).
pub const MAX_YIELD_REPORT_IDENTITIES: usize = 65_536;

/// `crawl.yield.min_documents` (spec #4752, #4846).
pub const CRAWL_YIELD_MIN_DOCUMENTS: Setting = Setting {
    name: "crawl.yield.min_documents",
    description: "Optional minimum number of distinct qualifying documents a crawl must commit to pass its Success check. Fixed for the Run; absent (`null`) disables yield tracking with zero overhead.",
    kind: ValueKind::CountFromOne,
    default: null,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.yield.output` (spec #4752, #4846).
pub const CRAWL_YIELD_OUTPUT: Setting = Setting {
    name: "crawl.yield.output",
    description: "Which committed output qualifies a document for `crawl.yield.min_documents`: `records` (any Dataset Record), `dataset:<name>` (Records in that declared Dataset), or `documents` (any committed succeeded page). Fixed for the Run.",
    kind: ValueKind::Text,
    default: records_output,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.yield.eligibility` (spec #4752, #4846).
pub const CRAWL_YIELD_ELIGIBILITY: Setting = Setting {
    name: "crawl.yield.eligibility",
    description: "Deterministic eligibility filter for `crawl.yield.min_documents`: `committed`, `non_empty`, `label:<l1[,l2]>`, or `fields:<f1[,f2]>`. Fixed for the Run.",
    kind: ValueKind::Text,
    default: committed_eligibility,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `crawl.yield.normalize_url` (spec #4752, #4846).
pub const CRAWL_YIELD_NORMALIZE_URL: Setting = Setting {
    name: "crawl.yield.normalize_url",
    description: "How each committed document's final URL is normalized before counting distinct documents for `crawl.yield.min_documents`: `canonical`, `strip_query`, or `exact`. Fixed for the Run.",
    kind: ValueKind::Choice(YIELD_NORMALIZE_URL_CHOICES),
    default: canonical_normalization,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Outcome of the crawl's declared minimum useful-document yield check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum YieldStatus {
    /// No minimum useful yield was declared for the Run.
    NotDeclared,
    /// Proven distinct qualifying documents met or exceeded `minimum`.
    Passed,
    /// Proven distinct qualifying documents fell below `minimum` (`rejected`).
    Shortfall,
    /// Yield evidence could not be read or verified (`needs_review` unless already `rejected`).
    Unavailable,
    /// The crawl (or at least one Partition) is still running; no terminal yield verdict yet.
    Running,
}

/// A preserved ending snapshot of a crawl's yield assessment across stop/resume cycles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct YieldEndingSnapshot {
    /// When this ending occurred.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub ended_at: SystemTime,
    /// The Run's Lifecycle at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lifecycle: Lifecycle,
    /// The Run's Verdict at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub verdict: Verdict,
    /// The Run's Completeness at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub completeness: Completeness,
    /// Proven qualifying documents at this ending; `None` when evidence was unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub qualified: Option<u64>,
    /// Yield check status at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: YieldStatus,
}

/// Typed comparison input produced from a crawl's ending for downstream
/// missing-Record comparison and soft-deletion guards (#1045, #1060, #1106).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct YieldComparisonInput {
    /// The Run's Lifecycle at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lifecycle: Lifecycle,
    /// The Run's Verdict at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub verdict: Verdict,
    /// The Run's Completeness at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub completeness: Completeness,
    /// Declared minimum useful documents, or `None` when no minimum was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub minimum: Option<u64>,
    /// Proven distinct qualifying documents, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub qualified: Option<u64>,
    /// Yield check status at this ending.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub yield_status: YieldStatus,
    /// Whether this ending satisfies the prerequisite proof for downstream
    /// missing-Record deletion comparison (never authorizes deletion by itself).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub eligible_for_deletion_comparison: bool,
    /// Whether this ending may advance a Baseline (`Finished`, not `Rejected`,
    /// and not `Incomplete`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub baseline_eligible: bool,
    /// Reasons withholding deletion eligibility or Baseline advancement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub withheld_reasons: Vec<String>,
}

/// Useful-document yield report attached to a crawl's `RunReport` when
/// `crawl.yield.min_documents` is declared (spec #4752, #4846, #4847).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct YieldReport {
    /// Declared minimum useful documents (`crawl.yield.min_documents`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub minimum: u64,
    /// Required output (`crawl.yield.output`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub output: String,
    /// Deterministic eligibility filter (`crawl.yield.eligibility`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub eligibility: String,
    /// Final URL normalization rule (`crawl.yield.normalize_url`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub normalize_url: String,
    /// Proven distinct qualifying documents; `None` when evidence is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub qualified: Option<u64>,
    /// Assessment status (`passed`, `shortfall`, `unavailable`, or `running`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: YieldStatus,
    /// Minimal hashed identity keys of qualifying documents for Partition union aggregation
    /// without retaining page content or raw URLs. Omitted on standalone crawls and bounded
    /// by [`MAX_YIELD_REPORT_IDENTITIES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub identities: Vec<String>,
    /// The member Run's local Verdict before this yield check was applied, used during
    /// Partition aggregation so stripping member-local yield verdicts never guesses from
    /// reason-code strings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pre_yield_verdict: Option<Verdict>,
    /// Distinct prior ending snapshots preserved across stop/resume cycles, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub prior_endings: Vec<YieldEndingSnapshot>,
    /// Typed comparison-input decision summary for downstream consumers (#1045, #1060, #1106).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub comparison: Option<YieldComparisonInput>,
}

/// Builds a [`YieldComparisonInput`] from a crawl ending's axes and optional yield state.
#[must_use]
pub fn build_comparison_input(
    lifecycle: Lifecycle,
    verdict: &Verdict,
    completeness: Completeness,
    minimum: Option<u64>,
    qualified: Option<u64>,
    yield_status: YieldStatus,
) -> YieldComparisonInput {
    let mut withheld_reasons = Vec::new();
    if lifecycle != Lifecycle::Finished {
        withheld_reasons.push(format!("lifecycle_{}", lifecycle.as_str()));
    }
    if completeness != Completeness::Complete {
        withheld_reasons.push(format!("completeness_{}", completeness.as_str()));
    }
    // Unrelated `NeedsReview` reasons do not veto deletion comparison (#4752);
    // unavailable yield evidence is withheld explicitly below via `YieldStatus::Unavailable`.
    if *verdict == Verdict::Rejected {
        withheld_reasons.push(format!("verdict_{}", verdict.as_str()));
    }
    match yield_status {
        YieldStatus::Shortfall => withheld_reasons.push(YIELD_SHORTFALL.to_owned()),
        YieldStatus::Unavailable => withheld_reasons.push(YIELD_EVIDENCE_UNAVAILABLE.to_owned()),
        YieldStatus::Running => withheld_reasons.push("yield_running".to_owned()),
        YieldStatus::Passed | YieldStatus::NotDeclared => {}
    }
    let eligible_for_deletion_comparison = withheld_reasons.is_empty();
    let baseline_eligible = lifecycle == Lifecycle::Finished
        && *verdict != Verdict::Rejected
        && completeness != Completeness::Incomplete;
    YieldComparisonInput {
        lifecycle,
        verdict: verdict.clone(),
        completeness,
        minimum,
        qualified,
        yield_status,
        eligible_for_deletion_comparison,
        baseline_eligible,
        withheld_reasons,
    }
}

/// Every catalog entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        CRAWL_YIELD_MIN_DOCUMENTS,
        CRAWL_YIELD_OUTPUT,
        CRAWL_YIELD_ELIGIBILITY,
        CRAWL_YIELD_NORMALIZE_URL,
    ],
    hook_stages: &[],
    shared_type_values: &[SharedTypeValue {
        shared_type: SharedType::CompletenessReasonCode,
        name: SOURCE_FAILED,
        description: "One or more admitted discovery sources (sitemap, nested sitemap, or syndication feed) definitively failed to fetch or parse, counted once per affected source: `incomplete`.",
        arrived_in: ARRIVED_IN,
    }],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_comparison_input_respects_baseline_and_deletion_rules() {
        // Unrelated NeedsReview does NOT veto deletion comparison and permits Baseline (#4752).
        let unrelated_review = build_comparison_input(
            Lifecycle::Finished,
            &Verdict::NeedsReview,
            Completeness::Complete,
            Some(10),
            Some(10),
            YieldStatus::Passed,
        );
        assert!(unrelated_review.eligible_for_deletion_comparison);
        assert!(unrelated_review.baseline_eligible);
        assert_eq!(unrelated_review.withheld_reasons, Vec::<String>::new());

        // Unavailable yield evidence withholds deletion while still permitting Baseline.
        let unavail = build_comparison_input(
            Lifecycle::Finished,
            &Verdict::NeedsReview,
            Completeness::Complete,
            Some(10),
            None,
            YieldStatus::Unavailable,
        );
        assert!(!unavail.eligible_for_deletion_comparison);
        assert!(unavail.baseline_eligible);
        assert_eq!(unavail.withheld_reasons, vec![YIELD_EVIDENCE_UNAVAILABLE]);

        // Unverified coverage permits Baseline without authorizing deletion.
        let unverified = build_comparison_input(
            Lifecycle::Finished,
            &Verdict::Verified,
            Completeness::Unverified,
            Some(10),
            Some(10),
            YieldStatus::Passed,
        );
        assert!(!unverified.eligible_for_deletion_comparison);
        assert!(unverified.baseline_eligible);
        assert_eq!(unverified.withheld_reasons, vec!["completeness_unverified"]);

        // Failed, Rejected, and Incomplete are neither Baseline-eligible nor deletion-eligible.
        for case in [
            build_comparison_input(
                Lifecycle::Failed,
                &Verdict::Verified,
                Completeness::Complete,
                None,
                None,
                YieldStatus::NotDeclared,
            ),
            build_comparison_input(
                Lifecycle::Finished,
                &Verdict::Rejected,
                Completeness::Complete,
                Some(10),
                Some(5),
                YieldStatus::Shortfall,
            ),
            build_comparison_input(
                Lifecycle::Finished,
                &Verdict::Verified,
                Completeness::Incomplete,
                Some(10),
                Some(10),
                YieldStatus::Passed,
            ),
            build_comparison_input(
                Lifecycle::Stopped,
                &Verdict::Verified,
                Completeness::Incomplete,
                Some(10),
                Some(5),
                YieldStatus::Shortfall,
            ),
            build_comparison_input(
                Lifecycle::Running,
                &Verdict::Verified,
                Completeness::Complete,
                Some(10),
                Some(5),
                YieldStatus::Running,
            ),
        ] {
            assert!(!case.baseline_eligible, "{case:?}");
            assert!(!case.eligible_for_deletion_comparison, "{case:?}");
            assert!(!case.withheld_reasons.is_empty(), "{case:?}");
        }
    }
}
