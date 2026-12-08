//! The `observe` AI verb on pages and locators (ADR 0091): `page.observe` and
//! `locator.observe`, returning candidate elements (`Observed`), how the step
//! was resolved (`StepReport` / `StepSource`), and the step's [`ModelUsage`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, Locator, PageId};
use crate::catalog::{Operation, OperationClass, OperationKind, Reach, Stability, schema_of};
use crate::open_value::UnknownValue;
use crate::run::ModelUsage;

/// How an AI verb step was resolved (ADR 0091), open (ADR 0079).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum StepSource {
    /// Replayed from the Run's Plan with no model call.
    Plan,
    /// Compiled by a model because the Plan lacked this entry.
    Model,
    /// Recompiled once by a model after the Plan entry drifted.
    Repair,
    /// Reused from the Effect journal without performing it again (ADR 0010).
    Journal,
    /// A source a newer engine reports that this reader does not know, kept as
    /// received.
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

/// How an AI verb step was resolved (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepReport {
    /// Whether the step came from the Plan, a fresh model call, a Repair, or
    /// the Effect journal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source: StepSource,
    /// The Model reference that answered the step when a model ran; absent
    /// when replayed without a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub model: Option<String>,
}

/// One candidate returned by `page.observe` or `locator.observe` (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Observed {
    /// A plain locator for the candidate element, usable with any page API
    /// call.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The model's description of why this element fits the instruction.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub description: String,
    /// The page API expression reaching this element in the caller's language
    /// (ADR 0079).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
}

/// What `page.observe` and `locator.observe` answer: the `StepResult` wire
/// shape carrying `output`, `step` and `usage` (ADRs 0091 and 0101).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ObserveResult {
    /// Candidate elements matching the instruction; empty when nothing fits.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub output: Vec<Observed>,
    /// How the step was resolved.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub step: StepReport,
    /// The Usage of the model calls made for this step (ADR 0101).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage: ModelUsage,
}

/// What `page.observe` takes: the page, the instruction, and optional model
/// and timeout overrides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageObserveParams {
    /// The page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// What elements to look for on the page, in plain words.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub instruction: String,
    /// Optional Model reference (`<provider>/<model id>`) overriding `ai.model`
    /// for this call alone (ADR 0101).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub model: Option<String>,
    /// How long this AI call may take, in milliseconds, at least 1: absent for
    /// `timeout.ai`, `null` for none, though an enclosing timeout still applies
    /// (ADRs 0080 and 0091).
    #[serde(
        default,
        deserialize_with = "crate::settings::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("arrived_in" = "0.1", "setting" = "timeout.ai"))]
    pub timeout: Option<Option<u64>>,
}

/// What `locator.observe` takes: the scoping locator, the instruction, and
/// optional model and timeout overrides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorObserveParams {
    /// The locator whose matched element bounds what the model sees and may
    /// target; must match one element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// What elements to look for inside the scope element, in plain words.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub instruction: String,
    /// Optional Model reference (`<provider>/<model id>`) overriding `ai.model`
    /// for this call alone (ADR 0101).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub model: Option<String>,
    /// How long this AI call may take, in milliseconds, at least 1: absent for
    /// `timeout.ai`, `null` for none, though an enclosing timeout still applies
    /// (ADRs 0080 and 0091).
    #[serde(
        default,
        deserialize_with = "crate::settings::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("arrived_in" = "0.1", "setting" = "timeout.ai"))]
    pub timeout: Option<Option<u64>>,
}

/// `page.observe`.
pub const PAGE_OBSERVE: Operation = Operation {
    name: "page.observe",
    description: "Needs a model unless its Plan entry replays: pass `model` or set `ai.model`. Finds elements matching `instruction` on the page without acting and returns each candidate with a plain locator, the model's description and its page API `code` in the caller's language, or an empty list when nothing fits. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<PageObserveParams>,
    result: schema_of::<ObserveResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.observe`.
pub const LOCATOR_OBSERVE: Operation = Operation {
    name: "locator.observe",
    description: "Needs a model unless its Plan entry replays: pass `model` or set `ai.model`. Finds elements inside the element this locator matches that fit `instruction` without acting, returning each candidate with a plain locator, the model's description and its page API `code` in the caller's language, or an empty list when nothing fits; the scope locator must match one element. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<LocatorObserveParams>,
    result: schema_of::<ObserveResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ObserveResult, Observed, StepReport, StepSource};
    use crate::page::{Locator, PageId};
    use crate::run::{ModelCounts, ModelUsage};

    #[test]
    fn unknown_step_source_is_preserved_through_round_trip() {
        let wire = json!({
            "output": [
                {
                    "locator": { "page_id": "page-1", "selector": "a.sign-in" },
                    "description": "Sign in link",
                    "code": "page.locator('a.sign-in')"
                }
            ],
            "step": {
                "source": "future_source",
                "model": "lab/qwen3"
            },
            "usage": {
                "calls": 1,
                "tokens": 120,
                "input_tokens": 100,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 20,
                "reasoning_tokens": 0,
                "price": null
            }
        });

        let parsed: ObserveResult = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(parsed.output.len(), 1);
        assert_eq!(
            parsed.output[0].locator,
            Locator::new(PageId("page-1".to_owned()), "a.sign-in")
        );
        assert!(matches!(parsed.step.source, StepSource::Unknown(_)));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
    }

    #[test]
    fn empty_observe_result_round_trips() {
        let result = ObserveResult {
            output: Vec::<Observed>::new(),
            step: StepReport {
                source: StepSource::Model,
                model: Some("lab/qwen3".to_owned()),
            },
            usage: ModelUsage {
                counts: ModelCounts::default(),
                by_model: std::collections::BTreeMap::new(),
            },
        };
        let encoded = serde_json::to_value(&result).unwrap();
        let decoded: ObserveResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, result);
    }
}
