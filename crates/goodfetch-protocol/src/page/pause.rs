//! The Human pause (ADRs 0092 and 0113): `page.pause` waits for a person in
//! the headful window or the Live view, stopping every enclosing clock while
//! Limits keep counting, holding the page's later Gestures while reads and
//! waits run, ending when `until` holds or a person answers via
//! `page.pause_answer`, and returning [`HumanPauseResult`].

use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::locator::LocatorQuery;
use super::route::UrlMatcher;
use super::{ARRIVED_IN, PageId};
use crate::catalog::{
    ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind, Reach, SharedType,
    SharedTypeValue, Stability, schema_of,
};
use crate::milliseconds::Milliseconds;

/// The condition that ends a Human pause by itself (ADR 0092): a locator
/// becoming visible on the page, or the page's URL matching a `UrlMatcher`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PauseUntil {
    /// A locator on the page becomes visible (supports plain CSS/XPath,
    /// semantic `getBy*`, and composed locator chains; ADRs 0085 and 0092).
    Visible {
        /// The page-independent locator query evaluated on the paused page.
        #[schemars(extend("arrived_in" = "0.1"))]
        locator: LocatorQuery,
    },
    /// The page's URL matches `url`.
    Url {
        /// The URL matcher, as `page.wait_for_url` takes it.
        #[schemars(extend("arrived_in" = "0.1"))]
        url: UrlMatcher,
    },
}

impl From<UrlMatcher> for PauseUntil {
    fn from(url: UrlMatcher) -> Self {
        Self::Url { url }
    }
}

impl From<&str> for PauseUntil {
    fn from(glob: &str) -> Self {
        Self::Url {
            url: UrlMatcher::Glob {
                pattern: glob.to_owned(),
            },
        }
    }
}

impl From<String> for PauseUntil {
    fn from(pattern: String) -> Self {
        Self::Url {
            url: UrlMatcher::Glob { pattern },
        }
    }
}

impl From<&String> for PauseUntil {
    fn from(pattern: &String) -> Self {
        Self::Url {
            url: UrlMatcher::Glob {
                pattern: pattern.clone(),
            },
        }
    }
}

impl From<LocatorQuery> for PauseUntil {
    fn from(locator: LocatorQuery) -> Self {
        Self::Visible { locator }
    }
}

impl From<&LocatorQuery> for PauseUntil {
    fn from(locator: &LocatorQuery) -> Self {
        Self::Visible {
            locator: locator.clone(),
        }
    }
}

/// What `page.pause` takes: the page, why it waits, the optional `until`
/// condition, and its optional `timeout`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PagePauseParams {
    /// The page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// Why the program paused, shown to the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
    /// The condition that ends the pause by itself; a person's "Done" or
    /// "Hand back" is accepted only while it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub until: Option<PauseUntil>,
    /// How long the pause may wait, in milliseconds, at least 1: absent for
    /// `timeout.human_pause`, `null` for no limit (ADR 0080).
    #[serde(
        default,
        deserialize_with = "crate::settings::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("arrived_in" = "0.1", "setting" = "timeout.human_pause"))]
    pub timeout: Option<Option<u64>>,
}

/// What ended a Human pause that succeeded (ADR 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PauseResolvedBy {
    /// Its `until` condition held.
    Condition,
    /// A person answered "Done" or "Hand back".
    Person,
}

/// What `page.pause` answers once its condition holds or a person answers
/// "Done" or "Hand back" (ADR 0092).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanPauseResult {
    /// Whether the `until` condition or a person's answer ended the pause.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub resolved_by: PauseResolvedBy,
    /// Who answered, when a person ended it; absent when `until` ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub person: Option<String>,
    /// How long the pause waited, in milliseconds on the wire (`Duration` in
    /// Rust, `timedelta` in Python, `number` in TypeScript; ADRs 0080 and 0092).
    #[serde(with = "crate::milliseconds")]
    #[schemars(with = "Milliseconds", extend("arrived_in" = "0.1"))]
    pub waited: Duration,
}

/// A person's answer to a waiting Human pause (ADR 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PauseAnswer {
    /// The person finished the step: accepted only while `until` holds (or
    /// at once when the pause has no `until`).
    Done,
    /// The person handed control back: ends a program's pause as `done`
    /// does.
    HandBack,
    /// The person declined the step: ends the pause with
    /// `human_pause_declined` carrying their note.
    Decline,
}

/// What `page.pause_answer` takes: the paused page, the person's answer, and
/// an optional note for `decline`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PagePauseAnswerParams {
    /// The paused page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The person's answer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub answer: PauseAnswer,
    /// The person's note, carried by `human_pause_declined` when declining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub note: Option<String>,
}

/// What `page.pause_answer` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PagePauseAnswered {
    /// Whether the waiting pause accepted the answer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted: bool,
    /// Why the answer was not accepted, such as when `until` does not hold
    /// yet or no pause waits on the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
}

/// A person declined the step a Human pause asked for (ADR 0092).
pub const HUMAN_PAUSE_DECLINED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "human_pause_declined",
    description: "A person declined the step `page.pause()` asked for, rather than finishing it. The details name the person and their note, when they gave one; the page stays open.",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `human_pause_declined` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanPauseDeclinedDetails {
    /// Who declined the pause, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub person: Option<String>,
    /// The note the person gave when declining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub note: Option<String>,
}

/// `page.pause`.
pub const PAGE_PAUSE: Operation = Operation {
    name: "page.pause",
    description: "Waits for a person in the headful window or the Live view, stopping every enclosing clock while Limits keep counting, holding the page's later Gestures while reads and waits run, and ending when `until` holds or a person answers `page.pause_answer` (ADRs 0092 and 0113). Closing the page's window or quitting the browser ends the pause with `call_cancelled` naming what closed, never `human_pause_declined`.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<PagePauseParams>,
    result: schema_of::<HumanPauseResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `page.pause_answer`.
pub const PAGE_PAUSE_ANSWER: Operation = Operation {
    name: "page.pause_answer",
    description: "Answers a Human pause waiting on a page as a person: `done` or `hand_back` (accepted only while `until` holds, or at once when there is no `until`) ends the pause and returns `HumanPauseResult`; `decline` ends it with `human_pause_declined` carrying the note. Offered only on a person's Client.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::PersonOnly,
    params: schema_of::<PagePauseAnswerParams>,
    result: schema_of::<PagePauseAnswered>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The "Needs you" kind for a waiting Human pause (ADRs 0006, 0031, 0092, 0102 and 0149).
pub const HUMAN_PAUSE_KIND: &str = "human_pause";

/// Shared-type registration for `human_pause` in `needs_you_kind`.
pub const HUMAN_PAUSE: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::NeedsYouKind,
    name: HUMAN_PAUSE_KIND,
    description: "A Session or Client waits in a Human pause for a person to finish a step in the headful window or the Live view, answer a consent wall, approve a login import, borrow, save, deletion, export, domain widening or re-import, or decline via `human_pause.answer` or `page.pause_answer`; details carry `raised_by`, `since`, optional `session`, `page`, `step`, `reason`, `until`, `deadline`, `consent_domain`, and for approval pauses `action`, `operation`, `domains`, optional `target_domain` and `widens_domains` (ADRs 0006, 0031, 0048, 0056, 0092, 0102, 0113 and 0149).",
    arrived_in: ARRIVED_IN,
};

/// A person answered "Done" while the Human pause's `until` condition did not
/// hold (ADR 0092).
pub const HUMAN_PAUSE_CONDITION_UNMET: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "human_pause_condition_unmet",
    description: "A person answered `done` (or `hand_back`) on a Human pause whose `until` condition does not hold yet. The pause stays waiting; finish the step until the condition holds, or answer `decline`.",
    group: ErrorGroup::Refused,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `human_pause_condition_unmet` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanPauseConditionUnmetDetails {
    /// The waiting pause's ID from `needs_you.list`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pause: String,
    /// The `until` condition that does not hold yet.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub until: String,
}

/// A person's answer to a waiting Human pause through `human_pause.answer`
/// (ADRs 0048, 0056 and 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HumanPauseAnswerChoice {
    /// The person finished the step: accepted only while `until` holds (or
    /// at once when the pause has no `until`), else `human_pause_condition_unmet`.
    Done,
    /// The person declined the step: ends a program's pause with
    /// `human_pause_declined` carrying their note, or returns the decline to
    /// an Agent's model.
    Decline,
    /// Accepts a consent-wall Human pause for this Run only, writing no user
    /// configuration (ADR 0048).
    ThisRun,
    /// Accepts a consent-wall Human pause and adds its domain to
    /// `consent.domains` in user configuration (ADR 0048).
    Always,
    /// Approves a pending login import, borrow, save, delete, or export
    /// approval pause for a model, Integration, or Recipe run (ADRs 0056, 0092).
    Approve,
    /// Approves adding an unlisted domain to a bound Session source's
    /// `domains`, widening it for the Session (ADRs 0056, 0092).
    AddDomain,
    /// Approves re-importing fresh cookies and storage from a Session's source
    /// during login recovery (ADRs 0006, 0056).
    ApproveReimport,
}

/// What `human_pause.answer` takes: the waiting pause's ID, the person's
/// answer, and an optional note for `decline` (ADRs 0048, 0056 and 0092).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HumanPauseAnswerParams {
    /// The waiting Human pause's ID from `needs_you.list`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pause: String,
    /// The person's answer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub answer: HumanPauseAnswerChoice,
    /// Optional note carried by `human_pause_declined` when declining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub note: Option<String>,
}

/// What `human_pause.answer` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanPauseAnswered {
    /// The pause ID that was answered.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pause: String,
    /// Whether the waiting pause accepted the answer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted: bool,
    /// When `always` persisted a consent domain to user configuration, that
    /// domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub persisted_domain: Option<String>,
}

/// `human_pause.answer` (ADRs 0048, 0056, 0092 and 0149).
pub const HUMAN_PAUSE_ANSWER: Operation = Operation {
    name: "human_pause.answer",
    description: "Answers a waiting Human pause as a person: `done` (accepted only while `until` holds, else `human_pause_condition_unmet`), `decline` (carrying an optional note), `this_run` or `always` for a consent-wall pause, `approve` for a login import, borrow, save, delete or export approval pause, `add_domain` to widen a bound Session source's `domains`, or `approve_reimport` to approve a login re-import. Offered only on a person's Client.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::PersonOnly,
    params: schema_of::<HumanPauseAnswerParams>,
    result: schema_of::<HumanPauseAnswered>,
    events: &[&crate::needs_you::NEEDS_YOU_CHANGED],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The "Needs you" kind for a Client acting for a model or a Recipe run
/// waiting for a person's approval (ADR 0056; ticket #745).
pub const APPROVAL_REQUESTED_KIND: &str = "approval_requested";

/// Shared-type registration for `approval_requested` in `needs_you_kind`.
pub const APPROVAL_REQUESTED: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::NeedsYouKind,
    name: APPROVAL_REQUESTED_KIND,
    description: "A Client acting for a model or a Recipe run waits for a person's approval of an unlisted domain navigation or a login import, borrow, save, deletion, or export (ADR 0056).",
    arrived_in: ARRIVED_IN,
};

/// What `needs_you.answer_approval` takes: the approval item's ID, whether the
/// person approves, and an optional note when declining (ADR 0056; #745).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NeedsYouAnswerApprovalParams {
    /// The pending approval item's ID from `needs_you.list`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: String,
    /// `true` to approve and continue; `false` to decline with `human_pause_declined`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub approve: bool,
    /// Optional note carried by `human_pause_declined` when declining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub note: Option<String>,
}

/// What `needs_you.answer_approval` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalAnswered {
    /// Whether the pending approval accepted the answer.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted: bool,
    /// Why the answer was not accepted, when `accepted` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<String>,
}

/// `needs_you.answer_approval` (ADR 0056; ticket #745).
pub const NEEDS_YOU_ANSWER_APPROVAL: Operation = Operation {
    name: "needs_you.answer_approval",
    description: "Approves or declines a pending Human pause waiting for a person's approval (such as a model's or Recipe's unlisted domain navigation or login import, borrow, save, deletion, or export, ADR 0056). Offered only on a person's Client.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::PersonOnly,
    params: schema_of::<NeedsYouAnswerApprovalParams>,
    result: schema_of::<ApprovalAnswered>,
    events: &[&crate::needs_you::NEEDS_YOU_CHANGED],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::{HumanPauseResult, PauseResolvedBy, PauseUntil};
    use crate::page::locator::{AriaRole, LocatorBy, LocatorQuery, LocatorStep, LocatorText};
    use crate::page::route::UrlMatcher;

    #[test]
    fn human_pause_result_waited_round_trips_as_wire_milliseconds() {
        let result = HumanPauseResult {
            resolved_by: PauseResolvedBy::Person,
            person: Some("alice".to_owned()),
            waited: Duration::from_millis(5000),
        };
        let encoded = serde_json::to_value(&result).unwrap();
        assert_eq!(
            encoded,
            json!({
                "resolved_by": "person",
                "person": "alice",
                "waited": 5000,
            })
        );
        let decoded: HumanPauseResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, result);

        let zero: HumanPauseResult =
            serde_json::from_value(json!({ "resolved_by": "condition", "waited": 0 })).unwrap();
        assert_eq!(zero.waited, Duration::ZERO);
        assert_eq!(zero.person, None);
    }

    #[test]
    fn pause_until_conversions_and_wire_shapes_cover_globs_matchers_and_composed_locators() {
        let from_str = PauseUntil::from("**/dashboard**");
        assert_eq!(
            serde_json::to_value(&from_str).unwrap(),
            json!({ "kind": "url", "url": { "kind": "glob", "pattern": "**/dashboard**" } })
        );
        assert_eq!(PauseUntil::from(String::from("**/dashboard**")), from_str);
        assert_eq!(PauseUntil::from(&String::from("**/dashboard**")), from_str);

        let regex = UrlMatcher::Regex {
            pattern: r"/dashboard$".to_owned(),
        };
        let from_matcher = PauseUntil::from(regex.clone());
        assert_eq!(from_matcher, PauseUntil::Url { url: regex });

        let mut semantic = LocatorQuery::by(LocatorBy::Role {
            role: AriaRole::Button,
            name: Some(LocatorText::Text("Continue".to_owned())),
            exact: None,
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        });
        semantic.steps.push(LocatorStep::First);
        let from_query = PauseUntil::from(&semantic);
        let encoded = serde_json::to_value(&from_query).unwrap();
        assert_eq!(
            encoded,
            json!({
                "kind": "visible",
                "locator": {
                    "by": { "kind": "role", "role": "button", "name": "Continue" },
                    "steps": [{ "kind": "first" }],
                }
            })
        );
        let decoded: PauseUntil = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, PauseUntil::from(semantic));

        let unknown_field = json!({
            "kind": "visible",
            "selector": "#legacy"
        });
        assert!(serde_json::from_value::<PauseUntil>(unknown_field).is_err());
    }
}
