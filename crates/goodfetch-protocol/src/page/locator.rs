//! Composed locator wire types (ADR 0085): a locator carries either a root
//! CSS/XPath selector or a Playwright semantic constructor (`getByRole`,
//! `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`,
//! `getByTitle`, `getByTestId`) and an ordered chain of composition steps
//! (`filter`, `and`, `or`, `first`, `last`, `nth`, and nested `locator`
//! steps) resolved by the engine in one page evaluation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PageId;

/// WAI-ARIA 1.2 role accepted by `getByRole` (ADR 0085, Playwright 1.64.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AriaRole {
    /// ARIA `alert` role.
    Alert,
    /// ARIA `alertdialog` role.
    Alertdialog,
    /// ARIA `application` role.
    Application,
    /// ARIA `article` role.
    Article,
    /// ARIA `banner` role.
    Banner,
    /// ARIA `blockquote` role.
    Blockquote,
    /// ARIA `button` role.
    Button,
    /// ARIA `caption` role.
    Caption,
    /// ARIA `cell` role.
    Cell,
    /// ARIA `checkbox` role.
    Checkbox,
    /// ARIA `code` role.
    Code,
    /// ARIA `columnheader` role.
    Columnheader,
    /// ARIA `combobox` role.
    Combobox,
    /// ARIA `complementary` role.
    Complementary,
    /// ARIA `contentinfo` role.
    Contentinfo,
    /// ARIA `definition` role.
    Definition,
    /// ARIA `deletion` role.
    Deletion,
    /// ARIA `dialog` role.
    Dialog,
    /// ARIA `directory` role.
    Directory,
    /// ARIA `document` role.
    Document,
    /// ARIA `emphasis` role.
    Emphasis,
    /// ARIA `feed` role.
    Feed,
    /// ARIA `figure` role.
    Figure,
    /// ARIA `form` role.
    Form,
    /// ARIA `generic` role.
    Generic,
    /// ARIA `grid` role.
    Grid,
    /// ARIA `gridcell` role.
    Gridcell,
    /// ARIA `group` role.
    Group,
    /// ARIA `heading` role.
    Heading,
    /// ARIA `img` role.
    Img,
    /// ARIA `insertion` role.
    Insertion,
    /// ARIA `link` role.
    Link,
    /// ARIA `list` role.
    List,
    /// ARIA `listbox` role.
    Listbox,
    /// ARIA `listitem` role.
    Listitem,
    /// ARIA `log` role.
    Log,
    /// ARIA `main` role.
    Main,
    /// ARIA `marquee` role.
    Marquee,
    /// ARIA `math` role.
    Math,
    /// ARIA `meter` role.
    Meter,
    /// ARIA `menu` role.
    Menu,
    /// ARIA `menubar` role.
    Menubar,
    /// ARIA `menuitem` role.
    Menuitem,
    /// ARIA `menuitemcheckbox` role.
    Menuitemcheckbox,
    /// ARIA `menuitemradio` role.
    Menuitemradio,
    /// ARIA `navigation` role.
    Navigation,
    /// ARIA `none` role.
    None,
    /// ARIA `note` role.
    Note,
    /// ARIA `option` role.
    Option,
    /// ARIA `paragraph` role.
    Paragraph,
    /// ARIA `presentation` role.
    Presentation,
    /// ARIA `progressbar` role.
    Progressbar,
    /// ARIA `radio` role.
    Radio,
    /// ARIA `radiogroup` role.
    Radiogroup,
    /// ARIA `region` role.
    Region,
    /// ARIA `row` role.
    Row,
    /// ARIA `rowgroup` role.
    Rowgroup,
    /// ARIA `rowheader` role.
    Rowheader,
    /// ARIA `scrollbar` role.
    Scrollbar,
    /// ARIA `search` role.
    Search,
    /// ARIA `searchbox` role.
    Searchbox,
    /// ARIA `separator` role.
    Separator,
    /// ARIA `slider` role.
    Slider,
    /// ARIA `spinbutton` role.
    Spinbutton,
    /// ARIA `status` role.
    Status,
    /// ARIA `strong` role.
    Strong,
    /// ARIA `subscript` role.
    Subscript,
    /// ARIA `superscript` role.
    Superscript,
    /// ARIA `switch` role.
    Switch,
    /// ARIA `tab` role.
    Tab,
    /// ARIA `table` role.
    Table,
    /// ARIA `tablist` role.
    Tablist,
    /// ARIA `tabpanel` role.
    Tabpanel,
    /// ARIA `term` role.
    Term,
    /// ARIA `textbox` role.
    Textbox,
    /// ARIA `time` role.
    Time,
    /// ARIA `timer` role.
    Timer,
    /// ARIA `toolbar` role.
    Toolbar,
    /// ARIA `tooltip` role.
    Tooltip,
    /// ARIA `tree` role.
    Tree,
    /// ARIA `treegrid` role.
    Treegrid,
    /// ARIA `treeitem` role.
    Treeitem,
}

impl AriaRole {
    /// The canonical lowercase ARIA role token as spelled in HTML and
    /// Playwright.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }
}

/// A Playwright semantic locator constructor (ADR 0085): `getByRole`,
/// `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, `getByTitle`
/// or `getByTestId`. All pierce open shadow roots, matching whitespace-
/// normalized case-insensitive substrings by default unless `exact` is `true`
/// (except `test_id`, which matches the configured `locator.test_id_attribute`
/// value exactly unless given a regex).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocatorBy {
    /// `getByRole(role, options?)`: matches elements by explicit or implicit
    /// ARIA role and optional accessible name / state attributes.
    Role {
        /// The explicit or implicit WAI-ARIA role to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        role: AriaRole,
        /// Optional accessible name matcher.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        name: Option<LocatorText>,
        /// When `true`, `name` matches the whole normalized accessible name
        /// case-sensitively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exact: Option<bool>,
        /// Filters by checked state (`checkbox`, `radio`, `switch`, etc.).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        checked: Option<bool>,
        /// Filters by disabled state (`:disabled` or `aria-disabled="true"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        disabled: Option<bool>,
        /// Filters by `aria-expanded` (or `<details open>` for `<summary>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        expanded: Option<bool>,
        /// When `true`, includes elements normally hidden from the
        /// accessibility tree (`display: none`, `visibility: hidden`,
        /// `aria-hidden="true"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        include_hidden: Option<bool>,
        /// Filters headings by level (`h1`–`h6` or `aria-level`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        level: Option<u32>,
        /// Filters by `aria-pressed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        pressed: Option<bool>,
        /// Filters by selected state (`<option selected>` or `aria-selected`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        selected: Option<bool>,
    },
    /// `getByText(text, { exact? })`: matches the deepest elements whose
    /// normalized text matches `text`.
    Text {
        /// Text substring or regular expression to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: LocatorText,
        /// When `true`, matches the whole normalized text case-sensitively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exact: Option<bool>,
    },
    /// `getByLabel(text, { exact? })`: matches form controls associated with a
    /// `<label>`, `aria-labelledby`, or `aria-label` matching `text`.
    Label {
        /// Label text substring or regular expression to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: LocatorText,
        /// When `true`, matches the whole normalized label case-sensitively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exact: Option<bool>,
    },
    /// `getByPlaceholder(text, { exact? })`: matches elements whose
    /// `placeholder` attribute matches `text`.
    Placeholder {
        /// Placeholder text substring or regular expression to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: LocatorText,
        /// When `true`, matches the whole normalized placeholder
        /// case-sensitively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exact: Option<bool>,
    },
    /// `getByAltText(text, { exact? })`: matches elements whose `alt`
    /// attribute matches `text`.
    AltText {
        /// Alt text substring or regular expression to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: LocatorText,
        /// When `true`, matches the whole normalized alt text case-sensitively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exact: Option<bool>,
    },
    /// `getByTitle(text, { exact? })`: matches elements whose `title`
    /// attribute matches `text`.
    Title {
        /// Title text substring or regular expression to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        text: LocatorText,
        /// When `true`, matches the whole normalized title case-sensitively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exact: Option<bool>,
    },
    /// `getByTestId(testId)`: matches elements whose configured
    /// `locator.test_id_attribute` (`data-testid` by default) equals `test_id`
    /// (case-sensitively) or matches the regular expression.
    TestId {
        /// Exact test-id attribute value or regular expression to match.
        #[schemars(extend("arrived_in" = "0.1"))]
        test_id: LocatorText,
    },
}

/// A locator (ADR 0085): what an action looks for on a page, resolved
/// again at each use, never a handle on an element. Carries either a root CSS
/// selector (piercing open shadow roots), an XPath expression (`//`, `..` or
/// `xpath=`, never piercing shadow roots), or a semantic `by` constructor
/// (`getByRole`, `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`,
/// `getByTitle`, `getByTestId`, piercing open shadow roots), plus an optional
/// ordered chain of composition steps resolved in one page read. Whether it
/// reaches inside a closed shadow root depends on the browser (ADR 0121): on
/// Chromium CSS and `getBy*` also reach closed author shadow roots (never
/// user-agent roots, never through XPath), so a locator unique on Firefox or
/// WebKit can raise `target_not_unique` there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    /// The page it looks on.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// A CSS selector (piercing open shadow roots) or an XPath expression
    /// (`//`, `..` or `xpath=`, light DOM only). Empty when `by` is set.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub selector: String,
    /// Optional Playwright semantic constructor (`getBy*`, ADR 0085) used as
    /// the root of this locator instead of `selector`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1", "catalog_only" = true))]
    pub by: Option<LocatorBy>,
    /// Ordered composition steps applied after matching the root (ADR 0085).
    /// Empty for a plain locator.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1", "catalog_only" = true))]
    pub steps: Vec<LocatorStep>,
}

impl Locator {
    /// Builds a plain locator on `page_id` matching CSS or XPath `selector`.
    #[must_use]
    pub fn new(page_id: PageId, selector: impl Into<String>) -> Self {
        Self {
            page_id,
            selector: selector.into(),
            by: None,
            steps: Vec::new(),
        }
    }

    /// Builds a locator on `page_id` starting from a `getBy*` constructor.
    #[must_use]
    pub fn by(page_id: PageId, by: LocatorBy) -> Self {
        Self {
            page_id,
            selector: String::new(),
            by: Some(by),
            steps: Vec::new(),
        }
    }

    /// This locator's page-independent query (its root and composed steps).
    #[must_use]
    pub fn query(&self) -> LocatorQuery {
        LocatorQuery {
            selector: self.selector.clone(),
            by: self.by.clone(),
            steps: self.steps.clone(),
        }
    }
}

/// A page-independent locator chain used inside composed steps (`filter.has`,
/// `filter.has_not`, `and`, `or`, and nested `locator` steps; ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorQuery {
    /// A CSS selector or XPath expression; empty when `by` is set.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub selector: String,
    /// Optional Playwright semantic constructor (`getBy*`, ADR 0085).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub by: Option<LocatorBy>,
    /// Ordered composition steps applied after matching the root.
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
            by: None,
            steps: Vec::new(),
        }
    }

    /// Builds a page-independent locator query starting from a `getBy*`
    /// constructor.
    #[must_use]
    pub fn by(by: LocatorBy) -> Self {
        Self {
            selector: String::new(),
            by: Some(by),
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

    use super::{
        AriaRole, Locator, LocatorBy, LocatorQuery, LocatorRegex, LocatorStep, LocatorText,
    };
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
            by: None,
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
    fn semantic_constructors_round_trip_every_variant() {
        let constructors = [
            LocatorBy::Role {
                role: AriaRole::Button,
                name: Some(LocatorText::Text("Save".to_owned())),
                exact: Some(true),
                checked: None,
                disabled: Some(false),
                expanded: None,
                include_hidden: None,
                level: None,
                pressed: None,
                selected: None,
            },
            LocatorBy::Text {
                text: LocatorText::Text("Hello".to_owned()),
                exact: Some(false),
            },
            LocatorBy::Label {
                text: LocatorText::Text("Email".to_owned()),
                exact: None,
            },
            LocatorBy::Placeholder {
                text: LocatorText::Text("Search...".to_owned()),
                exact: None,
            },
            LocatorBy::AltText {
                text: LocatorText::Text("Logo".to_owned()),
                exact: Some(true),
            },
            LocatorBy::Title {
                text: LocatorText::Text("Close".to_owned()),
                exact: None,
            },
            LocatorBy::TestId {
                test_id: LocatorText::Text("submit-btn".to_owned()),
            },
        ];
        for constructor in constructors {
            let locator = Locator::by(PageId("page-1".to_owned()), constructor);
            let encoded = serde_json::to_value(&locator).unwrap();
            let decoded: Locator = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, locator);
        }
        assert_eq!(AriaRole::Alertdialog.as_str(), "alertdialog");
        assert_eq!(AriaRole::Menuitemcheckbox.as_str(), "menuitemcheckbox");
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
        assert!(minors.contains_key("locator.by"));
        assert!(minors.contains_key("locator.steps"));
        assert!(minors.contains_key("locator.steps.*.has_text"));
    }
}
