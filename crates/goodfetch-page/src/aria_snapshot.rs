//! Pure accessibility snapshot script composition, argument encoding, and
//! typed CDP result decoding (ADRs 0091 and 0121, #2464). One canonical DOM
//! walk (`aria_snapshot/snapshot.js`) serves both `page.aria_snapshot` and
//! `locator.aria_snapshot`, running synchronously in the guard's isolated
//! world in one engine read with zero scrolling and no Element references in
//! default mode.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::locator::{LocatorRef, wrap_call_function};

/// Canonical JS source shared by [`PAGE_SCRIPT`] and [`locator_script`].
const RAW_SCRIPT: &str = include_str!("aria_snapshot/snapshot.js");

/// `Runtime.callFunctionOn` declaration for `page.aria_snapshot`, passing
/// `null` for `resolveLocator` so whole-page reads carry no locator resolver
/// overhead.
pub const PAGE_SCRIPT: &str = concat!(
    "function(arg) { return (",
    include_str!("aria_snapshot/snapshot.js"),
    ")(arg, null); }"
);

/// `Runtime.callFunctionOn` declaration for `locator.aria_snapshot`, wrapped
/// with the canonical `resolveLocator` helper so composed locators, `getBy*`,
/// XPath, and open/closed shadow roots resolve identically to every other
/// locator call.
pub(crate) fn locator_script() -> &'static str {
    static WRAPPED: LazyLock<String> = LazyLock::new(|| wrap_call_function(RAW_SCRIPT));
    WRAPPED.as_str()
}

/// Options encoded into [`PAGE_SCRIPT`]'s single JSON argument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PageArgument {
    /// Maximum depth of the snapshot tree; `null` for unlimited.
    pub depth: Option<u32>,
    /// Whether to append `[box=x,y,width,height]` to every node.
    pub boxes: bool,
}

/// Builds the JSON argument for [`PAGE_SCRIPT`].
#[must_use]
pub const fn page_argument(depth: Option<u32>, boxes: bool) -> PageArgument {
    PageArgument { depth, boxes }
}

/// Builds the JSON argument for [`locator_script`].
#[must_use]
pub fn locator_argument(
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    depth: Option<u32>,
    boxes: bool,
) -> Value {
    json!({
        "locator": {
            "selector": locator.selector,
            "by": locator.by,
            "steps": locator.steps,
        },
        "test_id_attribute": test_id_attribute,
        "depth": depth,
        "boxes": boxes,
    })
}

/// Decoded answer of [`PAGE_SCRIPT`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PageAnswer {
    /// Snapshot captured successfully.
    Ok { snapshot: String },
}

/// Decoded answer of [`locator_script`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum LocatorAnswer {
    /// Unique element matched and snapshotted.
    Ok { snapshot: String },
    /// No element matched the locator yet.
    Missing,
    /// More than one element matched the locator.
    Ambiguous { matches: Vec<String> },
    /// Selector or XPath expression failed to parse in the DOM.
    Invalid {
        selector: Option<String>,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_argument_serializes_depth_and_boxes() {
        let arg = serde_json::to_value(page_argument(Some(2), true)).unwrap();
        assert_eq!(arg, json!({ "depth": 2, "boxes": true }));

        let default_arg = serde_json::to_value(page_argument(None, false)).unwrap();
        assert_eq!(default_arg, json!({ "depth": null, "boxes": false }));
    }

    #[test]
    fn locator_answer_decodes_all_variants() {
        let ok: LocatorAnswer =
            serde_json::from_value(json!({ "status": "ok", "snapshot": "- button \"Go\"" }))
                .unwrap();
        assert_eq!(
            ok,
            LocatorAnswer::Ok {
                snapshot: "- button \"Go\"".to_owned()
            }
        );

        let missing: LocatorAnswer =
            serde_json::from_value(json!({ "status": "missing" })).unwrap();
        assert_eq!(missing, LocatorAnswer::Missing);

        let ambiguous: LocatorAnswer = serde_json::from_value(json!({
            "status": "ambiguous",
            "matches": ["<button>A", "<button>B"]
        }))
        .unwrap();
        assert_eq!(
            ambiguous,
            LocatorAnswer::Ambiguous {
                matches: vec!["<button>A".to_owned(), "<button>B".to_owned()]
            }
        );

        let invalid: LocatorAnswer = serde_json::from_value(json!({
            "status": "invalid",
            "selector": "[bad",
            "message": "syntax error"
        }))
        .unwrap();
        assert_eq!(
            invalid,
            LocatorAnswer::Invalid {
                selector: Some("[bad".to_owned()),
                message: "syntax error".to_owned()
            }
        );
    }

    #[test]
    fn locator_script_wraps_resolve_locator() {
        let script = locator_script();
        assert!(script.contains("function ariaSnapshot"));
        assert!(script.contains("function resolveLocator"));
    }
}
