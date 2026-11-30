//! Composed locator wire types (ADR 0085): a locator carries a root CSS
//! selector (matching inside open shadow roots) and an ordered chain of
//! composition steps (`filter`, `and`, `or`, `first`, `last`, `nth`, and
//! nested `locator` steps) resolved by the engine in one page evaluation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PageId;

/// A locator (ADR 0085): what an action looks for on a page, resolved
/// again at each use, never a handle on an element. Carries a root CSS
/// selector (matching inside open shadow roots) and an optional ordered
/// chain of composition steps resolved in one page read. Whether it reaches
/// inside a closed shadow root depends on the browser (ADR 0121): a CSS
/// selector reaches open roots only today.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    /// The page it looks on.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// A CSS selector, which also matches inside open shadow roots.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub selector: String,
    /// Ordered composition steps applied after matching `selector` (ADR 0085).
    /// Empty for a plain locator.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1", "catalog_only" = true))]
    pub steps: Vec<LocatorStep>,
}

impl Locator {
    /// Builds a plain locator on `page_id` matching `selector`.
    #[must_use]
    pub fn new(page_id: PageId, selector: impl Into<String>) -> Self {
        Self {
            page_id,
            selector: selector.into(),
            steps: Vec::new(),
        }
    }

    /// This locator's page-independent query (its root selector and composed
    /// steps).
    #[must_use]
    pub fn query(&self) -> LocatorQuery {
        LocatorQuery {
            selector: self.selector.clone(),
            steps: self.steps.clone(),
        }
    }
}

/// A page-independent locator chain used inside composed steps (`filter.has`,
/// `filter.has_not`, `and`, `or`, and nested `locator` steps; ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorQuery {
    /// A CSS selector, which also matches inside open shadow roots.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub selector: String,
    /// Ordered composition steps applied after matching `selector`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub steps: Vec<LocatorStep>,
}

impl LocatorQuery {
    /// Builds a plain page-independent locator query matching `selector`.
    #[must_use]
    pub fn new(selector: impl Into<String>) -> Self {
        Self {
            selector: selector.into(),
            steps: Vec::new(),
        }
    }
}

/// Text filter value in `filter({ has_text, has_not_text })` (ADR 0085):
/// either a string (matched as a case-insensitive substring after whitespace
/// normalization) or a regular expression.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum LocatorText {
    /// Substring matched case-insensitively after normalizing whitespace.
    Text(String),
    /// Regular expression matched against normalized element text.
    Regex(LocatorRegex),
}

/// A regular expression used in a locator text filter (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorRegex {
    /// Regular expression source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pattern: String,
    /// Optional regular expression flags (such as `"i"`, `"m"`, `"s"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub flags: Option<String>,
}

/// One composition step in a locator chain (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocatorStep {
    /// Narrows matched elements by text, descendant locator, or visibility.
    Filter {
        /// Keeps elements whose normalized text matches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        has_text: Option<LocatorText>,
        /// Excludes elements whose normalized text matches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        has_not_text: Option<LocatorText>,
        /// Keeps elements that contain at least one match of this sub-locator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        has: Option<Box<LocatorQuery>>,
        /// Excludes elements that contain any match of this sub-locator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        has_not: Option<Box<LocatorQuery>>,
        /// When `true`, keeps only visible elements; when `false`, keeps only
        /// hidden elements.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        visible: Option<bool>,
    },
    /// Keeps only elements matched by both the current chain and `locator`.
    And {
        /// The other locator evaluated from the same scope.
        #[schemars(extend("arrived_in" = "0.1"))]
        locator: Box<LocatorQuery>,
    },
    /// Matches elements from either the current chain or `locator`, in
    /// document order without duplicates.
    Or {
        /// The alternative locator evaluated from the same scope.
        #[schemars(extend("arrived_in" = "0.1"))]
        locator: Box<LocatorQuery>,
    },
    /// Picks the first matched element (index 0), or none if empty.
    First,
    /// Picks the last matched element, or none if empty.
    Last,
    /// Picks the element at zero-based `index` (negative indices count from
    /// the end, as in Playwright), or none if out of range.
    Nth {
        /// Zero-based index into the current matches; negative counts from the end.
        #[schemars(extend("arrived_in" = "0.1"))]
        index: i64,
    },
    /// Evaluates a nested locator scoped under each currently matched element.
    Locator {
        /// The nested locator chain evaluated within each matched element.
        #[schemars(extend("arrived_in" = "0.1"))]
        locator: Box<LocatorQuery>,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Locator, LocatorQuery, LocatorRegex, LocatorStep, LocatorText};
    use crate::page::{LOCATOR_CLICK, PageId};

    #[test]
    fn plain_locator_round_trips_without_steps_field() {
        let plain = Locator::new(PageId("page-1".to_owned()), "#target");
        let encoded = serde_json::to_value(&plain).unwrap();
        assert_eq!(
            encoded,
            json!({ "page_id": "page-1", "selector": "#target" })
        );
        let decoded: Locator = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, plain);
    }

    #[test]
    fn composed_locator_round_trips_every_step_variant() {
        let locator = Locator {
            page_id: PageId("page-1".to_owned()),
            selector: "ul".to_owned(),
            steps: vec![
                LocatorStep::Locator {
                    locator: Box::new(LocatorQuery::new("li")),
                },
                LocatorStep::Filter {
                    has_text: Some(LocatorText::Text("Second".to_owned())),
                    has_not_text: Some(LocatorText::Regex(LocatorRegex {
                        pattern: "hidden".to_owned(),
                        flags: Some("i".to_owned()),
                    })),
                    has: Some(Box::new(LocatorQuery::new(".badge"))),
                    has_not: Some(Box::new(LocatorQuery::new(".disabled"))),
                    visible: Some(true),
                },
                LocatorStep::And {
                    locator: Box::new(LocatorQuery::new(".active")),
                },
                LocatorStep::Or {
                    locator: Box::new(LocatorQuery::new("#alt-btn")),
                },
                LocatorStep::First,
                LocatorStep::Last,
                LocatorStep::Nth { index: -1 },
            ],
        };
        let encoded = serde_json::to_value(&locator).unwrap();
        let decoded: Locator = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, locator);
    }

    #[test]
    fn unknown_step_or_filter_field_is_rejected() {
        let bad_kind = json!({
            "page_id": "page-1",
            "selector": "li",
            "steps": [{ "kind": "unknown" }]
        });
        assert!(serde_json::from_value::<Locator>(bad_kind).is_err());

        let bad_filter = json!({
            "page_id": "page-1",
            "selector": "li",
            "steps": [{ "kind": "filter", "unknown_opt": true }]
        });
        assert!(serde_json::from_value::<Locator>(bad_filter).is_err());
    }

    #[test]
    fn param_field_minors_terminates_on_recursive_locator_schema() {
        let minors = LOCATOR_CLICK.param_field_minors();
        assert!(minors.contains_key("locator.page_id"));
        assert!(minors.contains_key("locator.selector"));
        assert!(minors.contains_key("locator.steps"));
        assert!(minors.contains_key("locator.steps.*.has_text"));
    }
}
