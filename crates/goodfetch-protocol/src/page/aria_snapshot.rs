//! Accessibility snapshots of a page or locator (ADRs 0091 and 0121, #2464):
//! `page.aria_snapshot` and `locator.aria_snapshot` return the accessibility
//! tree as Playwright's YAML text. In default mode (`mode` omitted or
//! `"default"`), the output carries no Element references, masks Secret values,
//! never includes Session cookies, and never scrolls.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, Locator, PageId};
use crate::catalog::{Operation, OperationClass, OperationKind, Reach, Stability, schema_of};

/// The mode of an accessibility snapshot (ADR 0091).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AriaSnapshotMode {
    /// Playwright's plain accessibility tree text with no Element references,
    /// for a program's own use and `toMatchAriaSnapshot`.
    #[default]
    Default,
}

/// What `page.aria_snapshot` takes: the page and optional snapshot options
/// (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageAriaSnapshotParams {
    /// The page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The snapshot mode; `default` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mode: Option<AriaSnapshotMode>,
    /// Maximum depth of the snapshot tree; unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub depth: Option<u32>,
    /// When `true`, appends each element's viewport bounding box as
    /// `[box=x,y,width,height]`; `false` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub boxes: Option<bool>,
}

/// What `locator.aria_snapshot` takes: the locator and optional snapshot
/// options (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorAriaSnapshotParams {
    /// The locator whose matched element roots the snapshot subtree.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The snapshot mode; `default` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mode: Option<AriaSnapshotMode>,
    /// Maximum depth of the snapshot tree; unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub depth: Option<u32>,
    /// When `true`, appends each element's viewport bounding box as
    /// `[box=x,y,width,height]`; `false` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub boxes: Option<bool>,
}

/// What `page.aria_snapshot` and `locator.aria_snapshot` answer: the rendered
/// accessibility tree text (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AriaSnapshot {
    /// The rendered accessibility snapshot text.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub snapshot: String,
}

/// `page.aria_snapshot`.
pub const PAGE_ARIA_SNAPSHOT: Operation = Operation {
    name: "page.aria_snapshot",
    description: "Reads the page's accessibility tree as Playwright's YAML text (ADR 0091). With no `mode` or `mode: \"default\"`, returns plain page text with no Element references, Secret values masked and Session cookies never present; `depth` limits tree depth and `boxes` appends each element's viewport bounding box. A read never scrolls (ADR 0121). In `ai` mode, a list that declares more rows than it renders says so on a count line (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<PageAriaSnapshotParams>,
    result: schema_of::<AriaSnapshot>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.aria_snapshot`.
pub const LOCATOR_ARIA_SNAPSHOT: Operation = Operation {
    name: "locator.aria_snapshot",
    description: "Reads the accessibility subtree of the element the locator matches as Playwright's YAML text, waiting for a unique match under `timeout.action` (ADRs 0085 and 0091). With no `mode` or `mode: \"default\"`, returns plain text with no Element references, Secret values masked and Session cookies never present; `depth` limits tree depth and `boxes` appends each element's viewport bounding box. A read never scrolls (ADR 0121). In `ai` mode, a list that declares more rows than it renders says so on a count line (ADR 0121).",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<LocatorAriaSnapshotParams>,
    result: schema_of::<AriaSnapshot>,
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
    use super::*;

    #[test]
    fn page_aria_snapshot_params_default_and_explicit_mode_round_trip() {
        let minimal: PageAriaSnapshotParams =
            serde_json::from_value(serde_json::json!({ "page_id": "p-1" })).unwrap();
        assert_eq!(minimal.mode, None);
        assert_eq!(minimal.depth, None);
        assert_eq!(minimal.boxes, None);

        let full: PageAriaSnapshotParams = serde_json::from_value(serde_json::json!({
            "page_id": "p-1",
            "mode": "default",
            "depth": 2,
            "boxes": true
        }))
        .unwrap();
        assert_eq!(full.mode, Some(AriaSnapshotMode::Default));
        assert_eq!(full.depth, Some(2));
        assert_eq!(full.boxes, Some(true));
    }

    #[test]
    fn aria_snapshot_params_reject_unknown_fields() {
        let err = serde_json::from_value::<PageAriaSnapshotParams>(serde_json::json!({
            "page_id": "p-1",
            "unknown_option": true
        }))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field"));
    }
}
