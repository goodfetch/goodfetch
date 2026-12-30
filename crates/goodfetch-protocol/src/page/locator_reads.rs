//! Playwright's locator getters, state questions, and `all*` reads (ADRs 0085,
//! 0121, and 0140; spec #576, ticket #3281): `text_content`, `inner_text`,
//! `inner_html`, `input_value`, `get_attribute`, `bounding_box`, `is_enabled`,
//! `is_disabled`, `is_checked`, `is_editable`, `all_text_contents`, and
//! `all_inner_texts`.
//!
//! Together with `locator.is_visible`, `locator.is_hidden`, `locator.count`,
//! and the SDKs' `locator.all()`, these complete Playwright's 16-getter set.
//! Every read runs in one round trip through `goodfetch-page`'s
//! `page_reads::Reads`, never scrolls the page, and never takes a Gesture turn.
//! Single-element content getters and state questions wait for a unique match
//! under `timeout.action`; `all_text_contents` and `all_inner_texts` answer at
//! once and never wait.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, Locator, LocatorBool, LocatorQueryParams};
use crate::catalog::{Operation, OperationClass, OperationKind, Reach, Stability, schema_of};

/// What `locator.get_attribute` takes: the locator and the attribute name to
/// read (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorAttributeParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The attribute name, read as `Element.getAttribute(name)`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
}

/// What a single-element string getter (`locator.inner_text`,
/// `locator.inner_html`, `locator.input_value`) answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorString {
    /// The read text value.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: String,
}

/// What a nullable single-element string getter (`locator.text_content`,
/// `locator.get_attribute`) answers: `null` when the attribute or text content
/// is absent (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorOptionalString {
    /// The read string, or `null` when absent.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: Option<String>,
}

/// What a multi-element `all*` read (`locator.all_text_contents`,
/// `locator.all_inner_texts`) answers: one string per matched element in
/// document order, or an empty list when nothing matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorStrings {
    /// The read strings in document order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub values: Vec<String>,
}

/// An element's viewport bounding box in CSS pixels (ADR 0085).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BoundingBox {
    /// Distance from the main viewport's left edge, in CSS pixels.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub x: f64,
    /// Distance from the main viewport's top edge, in CSS pixels.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub y: f64,
    /// Width of the element's border box, in CSS pixels.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub width: f64,
    /// Height of the element's border box, in CSS pixels.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub height: f64,
}

/// What `locator.bounding_box` answers: the element's bounding box, or `null`
/// when the matched element is not rendered or has no box (ADR 0085).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LocatorBoundingBox {
    /// The element's viewport bounding box, or `null` when not visible.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: Option<BoundingBox>,
}

/// `locator.text_content`.
pub const LOCATOR_TEXT_CONTENT: Operation = Operation {
    name: "locator.text_content",
    description: "Reads `Node.textContent` of the element the locator matches in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). Raises `target_not_unique` on persistent ambiguity and `deadline_exceeded` when absent. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorOptionalString>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.inner_text`.
pub const LOCATOR_INNER_TEXT: Operation = Operation {
    name: "locator.inner_text",
    description: "Reads `HTMLElement.innerText` of the element the locator matches in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). Raises `target_not_unique` on persistent ambiguity and `deadline_exceeded` when absent. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorString>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.inner_html`.
pub const LOCATOR_INNER_HTML: Operation = Operation {
    name: "locator.inner_html",
    description: "Reads `Element.innerHTML` of the element the locator matches in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). Raises `target_not_unique` on persistent ambiguity and `deadline_exceeded` when absent. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorString>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.input_value`.
pub const LOCATOR_INPUT_VALUE: Operation = Operation {
    name: "locator.input_value",
    description: "Reads the current `.value` of the `<input>`, `<textarea>`, or `<select>` element the locator matches (following a `<label>` to its control) in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). Fails at once with `target_unsupported` on any other element kind. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorString>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.get_attribute`.
pub const LOCATOR_GET_ATTRIBUTE: Operation = Operation {
    name: "locator.get_attribute",
    description: "Reads attribute `name` of the element the locator matches in one round trip, waiting for a unique match under `timeout.action`, and answers `null` when the attribute is absent (ADR 0085). Raises `target_not_unique` on persistent ambiguity and `deadline_exceeded` when no element matches. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorAttributeParams>,
    result: schema_of::<LocatorOptionalString>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.bounding_box`.
pub const LOCATOR_BOUNDING_BOX: Operation = Operation {
    name: "locator.bounding_box",
    description: "Reads the viewport bounding box (`x`, `y`, `width`, `height`) of the element the locator matches in one round trip, waiting for a unique match under `timeout.action`, and answers `null` when the element is not rendered or has no box (ADR 0085). A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorBoundingBox>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.is_enabled`.
pub const LOCATOR_IS_ENABLED: Operation = Operation {
    name: "locator.is_enabled",
    description: "Answers whether the element the locator matches (following a `<label>` to its control) is enabled in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorBool>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.is_disabled`.
pub const LOCATOR_IS_DISABLED: Operation = Operation {
    name: "locator.is_disabled",
    description: "Answers whether the element the locator matches (following a `<label>` to its control) is disabled in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorBool>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.is_checked`.
pub const LOCATOR_IS_CHECKED: Operation = Operation {
    name: "locator.is_checked",
    description: "Answers whether the checkbox, radio input, or ARIA checkable element the locator matches (following a `<label>` to its control) is checked in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). Fails at once with `target_unsupported` on a non-checkable element. A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorBool>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.is_editable`.
pub const LOCATOR_IS_EDITABLE: Operation = Operation {
    name: "locator.is_editable",
    description: "Answers whether the element the locator matches (following a `<label>` to its control) is editable (enabled and non-read-only text/picked input, textarea, or contenteditable) in one round trip, waiting for a unique match under `timeout.action` (ADR 0085). A read never scrolls (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorBool>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.all_text_contents`.
pub const LOCATOR_ALL_TEXT_CONTENTS: Operation = Operation {
    name: "locator.all_text_contents",
    description: "Answers immediately, without waiting, with `Node.textContent` for every element the locator currently matches in one round trip (`[]` when nothing matches; never raises `target_not_unique`; ADR 0085). A read never scrolls, so a virtualized list returns only its rendered rows (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorStrings>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.all_inner_texts`.
pub const LOCATOR_ALL_INNER_TEXTS: Operation = Operation {
    name: "locator.all_inner_texts",
    description: "Answers immediately, without waiting, with `HTMLElement.innerText` for every element the locator currently matches in one round trip (`[]` when nothing matches; never raises `target_not_unique`; ADR 0085). A read never scrolls, so a virtualized list returns only its rendered rows (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::SdkOnly,
    params: schema_of::<LocatorQueryParams>,
    result: schema_of::<LocatorStrings>,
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

    use super::*;
    use crate::page::PageId;

    #[test]
    fn optional_string_serializes_absent_value_as_explicit_null() {
        let absent = LocatorOptionalString { value: None };
        let value = serde_json::to_value(&absent).expect("serializes");
        assert_eq!(value, json!({ "value": null }));
        assert_eq!(
            serde_json::from_value::<LocatorOptionalString>(value).expect("deserializes"),
            absent
        );
    }

    #[test]
    fn bounding_box_round_trips_present_and_absent() {
        let present = LocatorBoundingBox {
            value: Some(BoundingBox {
                x: 12.5,
                y: 24.0,
                width: 100.0,
                height: 40.5,
            }),
        };
        let encoded = serde_json::to_value(present).expect("serializes");
        assert_eq!(
            serde_json::from_value::<LocatorBoundingBox>(encoded).expect("deserializes"),
            present
        );
        let absent = LocatorBoundingBox { value: None };
        assert_eq!(
            serde_json::to_value(absent).expect("serializes"),
            json!({ "value": null })
        );
    }

    #[test]
    fn attribute_params_reject_unknown_fields() {
        let params = LocatorAttributeParams {
            locator: Locator::new(PageId("p1".to_owned()), "#item"),
            name: "data-id".to_owned(),
        };
        let encoded = serde_json::to_value(&params).expect("serializes");
        assert_eq!(
            serde_json::from_value::<LocatorAttributeParams>(encoded).expect("deserializes"),
            params
        );
        let extra = json!({
            "locator": { "page_id": "p1", "selector": "#item" },
            "name": "href",
            "extra": true
        });
        assert!(serde_json::from_value::<LocatorAttributeParams>(extra).is_err());
    }

    #[test]
    fn waiting_reads_are_round_trips_and_all_reads_are_queries() {
        assert_eq!(LOCATOR_TEXT_CONTENT.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_INNER_TEXT.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_INNER_HTML.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_INPUT_VALUE.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_GET_ATTRIBUTE.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_BOUNDING_BOX.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_IS_ENABLED.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_IS_DISABLED.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_IS_CHECKED.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_IS_EDITABLE.kind, OperationKind::RoundTrip);
        assert_eq!(LOCATOR_ALL_TEXT_CONTENTS.kind, OperationKind::Query);
        assert_eq!(LOCATOR_ALL_INNER_TEXTS.kind, OperationKind::Query);
    }
}
