//! Composed locator constructors and combinators (ADR 0085): `get_by_role`,
//! `get_by_text`, `get_by_label`, `get_by_placeholder`, `get_by_alt_text`,
//! `get_by_title`, `get_by_test_id`, `locator`, `filter`, `and`, `or`,
//! `first`, `last`, `nth`, and `all` on [`Page`] and [`Locator`]. Every
//! constructor and combinator builds a lazy value without I/O; `all()` queries
//! `count()` once without waiting and returns `nth(0..n-1)`.

use goodfetch_protocol::page::pause::PauseUntil;
use goodfetch_protocol::page::{
    AriaRole, Locator as WireLocator, LocatorBy, LocatorQuery, LocatorQueryParams, LocatorRegex,
    LocatorStep, LocatorText,
};

use crate::call::Query;
use crate::error::Error;
use crate::generated::handles::{Locator, Page};

/// Text matched by a semantic locator constructor or filter (ADR 0085): a
/// string (case-insensitive whitespace-normalized substring by default, or an
/// exact match when `exact` is `true`, and exact for `get_by_test_id`) or a
/// regular expression ([`LocatorRegex`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMatch(LocatorText);

impl TextMatch {
    /// Matches normalized text against a regular expression `pattern` with no
    /// flags (ADR 0085).
    #[must_use]
    pub fn regex(pattern: impl Into<String>) -> Self {
        Self(LocatorText::Regex(LocatorRegex {
            pattern: pattern.into(),
            flags: None,
        }))
    }

    /// Matches normalized text against a regular expression `pattern` with
    /// `flags` (such as `"i"`, `"m"`, `"s"`; ADR 0085).
    #[must_use]
    pub fn regex_with_flags(pattern: impl Into<String>, flags: impl Into<String>) -> Self {
        let flags = flags.into();
        Self(LocatorText::Regex(LocatorRegex {
            pattern: pattern.into(),
            flags: (!flags.is_empty()).then_some(flags),
        }))
    }

    pub(crate) fn into_wire(self) -> LocatorText {
        self.0
    }
}

impl From<&str> for TextMatch {
    fn from(value: &str) -> Self {
        Self(LocatorText::Text(value.to_owned()))
    }
}

impl From<&String> for TextMatch {
    fn from(value: &String) -> Self {
        Self(LocatorText::Text(value.clone()))
    }
}

impl From<String> for TextMatch {
    fn from(value: String) -> Self {
        Self(LocatorText::Text(value))
    }
}

impl From<LocatorRegex> for TextMatch {
    fn from(value: LocatorRegex) -> Self {
        Self(LocatorText::Regex(value))
    }
}

/// Options for [`Page::get_by_role`] and [`Locator::get_by_role`] (ADR 0085).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleOptions {
    name: Option<LocatorText>,
    exact: Option<bool>,
    checked: Option<bool>,
    disabled: Option<bool>,
    expanded: Option<bool>,
    include_hidden: Option<bool>,
    level: Option<u32>,
    pressed: Option<bool>,
    selected: Option<bool>,
}

impl RoleOptions {
    /// Matches elements whose accessible name matches `name`.
    #[must_use]
    pub fn name(mut self, name: impl Into<TextMatch>) -> Self {
        self.name = Some(name.into().into_wire());
        self
    }

    /// When `true`, `name` matches the whole normalized accessible name
    /// case-sensitively.
    #[must_use]
    pub fn exact(mut self, exact: bool) -> Self {
        self.exact = Some(exact);
        self
    }

    /// Filters by checked state (`checkbox`, `radio`, `switch`, etc.).
    #[must_use]
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    /// Filters by disabled state (`:disabled` or `aria-disabled="true"`).
    #[must_use]
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = Some(disabled);
        self
    }

    /// Filters by `aria-expanded` (or `<details open>` for `<summary>`).
    #[must_use]
    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = Some(expanded);
        self
    }

    /// When `true`, includes elements normally hidden from the accessibility
    /// tree (`display: none`, `visibility: hidden`, `aria-hidden="true"`).
    #[must_use]
    pub fn include_hidden(mut self, include_hidden: bool) -> Self {
        self.include_hidden = Some(include_hidden);
        self
    }

    /// Filters headings by level (`h1`–`h6` or `aria-level`).
    #[must_use]
    pub fn level(mut self, level: u32) -> Self {
        self.level = Some(level);
        self
    }

    /// Filters by `aria-pressed`.
    #[must_use]
    pub fn pressed(mut self, pressed: bool) -> Self {
        self.pressed = Some(pressed);
        self
    }

    /// Filters by selected state (`<option selected>` or `aria-selected`).
    #[must_use]
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = Some(selected);
        self
    }

    fn into_by(self, role: AriaRole) -> LocatorBy {
        LocatorBy::Role {
            role,
            name: self.name,
            exact: self.exact,
            checked: self.checked,
            disabled: self.disabled,
            expanded: self.expanded,
            include_hidden: self.include_hidden,
            level: self.level,
            pressed: self.pressed,
            selected: self.selected,
        }
    }
}

/// Options for `get_by_text`, `get_by_label`, `get_by_placeholder`,
/// `get_by_alt_text`, and `get_by_title` (ADR 0085).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextOptions {
    exact: Option<bool>,
}

impl TextOptions {
    /// When `true`, matches the whole normalized text case-sensitively.
    #[must_use]
    pub fn exact(mut self, exact: bool) -> Self {
        self.exact = Some(exact);
        self
    }
}

/// Options for [`Locator::filter`] (ADR 0085).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocatorFilterOptions {
    has_text: Option<LocatorText>,
    has_not_text: Option<LocatorText>,
    has: Option<Box<LocatorQuery>>,
    has_not: Option<Box<LocatorQuery>>,
    visible: Option<bool>,
}

impl LocatorFilterOptions {
    /// Keeps elements whose normalized text matches `text`.
    #[must_use]
    pub fn has_text(mut self, text: impl Into<TextMatch>) -> Self {
        self.has_text = Some(text.into().into_wire());
        self
    }

    /// Excludes elements whose normalized text matches `text`.
    #[must_use]
    pub fn has_not_text(mut self, text: impl Into<TextMatch>) -> Self {
        self.has_not_text = Some(text.into().into_wire());
        self
    }

    /// Keeps elements that contain at least one match of `locator`.
    #[must_use]
    pub fn has(mut self, locator: impl Into<LocatorQuery>) -> Self {
        self.has = Some(Box::new(locator.into()));
        self
    }

    /// Excludes elements that contain any match of `locator`.
    #[must_use]
    pub fn has_not(mut self, locator: impl Into<LocatorQuery>) -> Self {
        self.has_not = Some(Box::new(locator.into()));
        self
    }

    /// When `true`, keeps only visible elements; when `false`, keeps only
    /// hidden elements.
    #[must_use]
    pub fn visible(mut self, visible: bool) -> Self {
        self.visible = Some(visible);
        self
    }

    fn into_step(self) -> LocatorStep {
        LocatorStep::Filter {
            has_text: self.has_text,
            has_not_text: self.has_not_text,
            has: self.has,
            has_not: self.has_not,
            visible: self.visible,
        }
    }
}

impl From<&Locator> for LocatorQuery {
    fn from(locator: &Locator) -> Self {
        locator.id().query()
    }
}

impl From<Locator> for LocatorQuery {
    fn from(locator: Locator) -> Self {
        locator.id().query()
    }
}

fn pause_until_from_wire(wire: &WireLocator) -> Result<PauseUntil, Error> {
    if wire.by.is_some() || !wire.steps.is_empty() {
        return Err(Error::refused(
            "page.pause",
            "a Human pause `until` condition accepts only a plain selector locator, not a semantic (`get_by_*`) or chained locator",
            "Use `page.locator(selector)` with a plain CSS or XPath selector, or construct `PauseUntil::Visible { selector }` directly.",
        ));
    }
    if wire.selector.trim().is_empty() {
        return Err(Error::refused(
            "page.pause",
            "a Human pause `until` condition requires a non-empty selector",
            "Pass a non-empty CSS or XPath selector to `page.locator(selector)` or `PauseUntil::Visible { selector }`.",
        ));
    }
    Ok(PauseUntil::Visible {
        selector: wire.selector.clone(),
    })
}

impl TryFrom<&Locator> for PauseUntil {
    type Error = Error;

    /// Converts a plain CSS or XPath selector [`Locator`] into a
    /// [`PauseUntil::Visible`] condition (ADR 0092).
    ///
    /// # Errors
    ///
    /// Returns `invalid_params` when `locator` is semantic (`get_by_*`),
    /// chained (`first`, `filter`, `and`, `or`, `nth`, nested `locator`), or
    /// carries an empty or whitespace-only selector.
    fn try_from(locator: &Locator) -> Result<Self, Self::Error> {
        pause_until_from_wire(locator.id())
    }
}

impl TryFrom<Locator> for PauseUntil {
    type Error = Error;

    /// Converts a plain CSS or XPath selector [`Locator`] into a
    /// [`PauseUntil::Visible`] condition (ADR 0092).
    ///
    /// # Errors
    ///
    /// Returns `invalid_params` when `locator` is semantic (`get_by_*`),
    /// chained (`first`, `filter`, `and`, `or`, `nth`, nested `locator`), or
    /// carries an empty or whitespace-only selector.
    fn try_from(locator: Locator) -> Result<Self, Self::Error> {
        pause_until_from_wire(locator.id())
    }
}

impl Page {
    fn by(&self, by: LocatorBy) -> Locator {
        Locator {
            host: self.host.child(WireLocator::by(self.id().clone(), by)),
        }
    }

    /// Matches elements by explicit or implicit WAI-ARIA role and optional
    /// accessible name or state (ADR 0085).
    #[must_use]
    pub fn get_by_role(&self, role: AriaRole, options: RoleOptions) -> Locator {
        self.by(options.into_by(role))
    }

    /// Matches the deepest elements whose normalized text matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        self.by(LocatorBy::Text {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches form controls associated with a `<label>`, `aria-labelledby`,
    /// or `aria-label` matching `text` (ADR 0085).
    #[must_use]
    pub fn get_by_label(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        self.by(LocatorBy::Label {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches elements whose `placeholder` attribute matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_placeholder(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        self.by(LocatorBy::Placeholder {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches elements whose `alt` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_alt_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        self.by(LocatorBy::AltText {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches elements whose `title` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_title(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        self.by(LocatorBy::Title {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches elements whose configured `locator.test_id_attribute`
    /// (`data-testid` by default) matches `test_id` (ADR 0085).
    #[must_use]
    pub fn get_by_test_id(&self, test_id: impl Into<TextMatch>) -> Locator {
        self.by(LocatorBy::TestId {
            test_id: test_id.into().into_wire(),
        })
    }
}

impl Locator {
    fn with_step(&self, step: LocatorStep) -> Self {
        let mut wire = self.id().clone();
        wire.steps.push(step);
        Self {
            host: self.host.child(wire),
        }
    }

    fn nested_by(&self, by: LocatorBy) -> Self {
        self.with_step(LocatorStep::Locator {
            locator: Box::new(LocatorQuery::by(by)),
        })
    }

    /// Matches descendants of this locator by CSS selector (piercing open
    /// shadow roots) or XPath (`//`, `..`, or `xpath=`, light DOM only;
    /// ADR 0085). Whether it reaches inside a closed shadow root depends on
    /// the browser (ADR 0121): on Chromium CSS and `getBy*` also reach closed
    /// author shadow roots (never user-agent roots, never through XPath), so a
    /// locator unique on Firefox or WebKit can raise `target_not_unique`
    /// there.
    #[must_use]
    pub fn locator(&self, selector: impl Into<String>) -> Self {
        self.with_step(LocatorStep::Locator {
            locator: Box::new(LocatorQuery::new(selector)),
        })
    }

    /// Matches descendants by explicit or implicit WAI-ARIA role and optional
    /// accessible name or state (ADR 0085).
    #[must_use]
    pub fn get_by_role(&self, role: AriaRole, options: RoleOptions) -> Self {
        self.nested_by(options.into_by(role))
    }

    /// Matches the deepest descendants whose normalized text matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        self.nested_by(LocatorBy::Text {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches descendant form controls associated with a `<label>`,
    /// `aria-labelledby`, or `aria-label` matching `text` (ADR 0085).
    #[must_use]
    pub fn get_by_label(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        self.nested_by(LocatorBy::Label {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches descendants whose `placeholder` attribute matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_placeholder(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        self.nested_by(LocatorBy::Placeholder {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches descendants whose `alt` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_alt_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        self.nested_by(LocatorBy::AltText {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches descendants whose `title` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_title(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        self.nested_by(LocatorBy::Title {
            text: text.into().into_wire(),
            exact: options.exact,
        })
    }

    /// Matches descendants whose configured `locator.test_id_attribute`
    /// (`data-testid` by default) matches `test_id` (ADR 0085).
    #[must_use]
    pub fn get_by_test_id(&self, test_id: impl Into<TextMatch>) -> Self {
        self.nested_by(LocatorBy::TestId {
            test_id: test_id.into().into_wire(),
        })
    }

    /// Narrows matched elements by text, descendant locator, or visibility
    /// (ADR 0085).
    #[must_use]
    pub fn filter(&self, options: LocatorFilterOptions) -> Self {
        self.with_step(options.into_step())
    }

    /// Keeps only elements matched by both this locator and `locator`
    /// (ADR 0085).
    #[must_use]
    pub fn and(&self, locator: &Self) -> Self {
        self.with_step(LocatorStep::And {
            locator: Box::new(locator.id().query()),
        })
    }

    /// Matches elements matched by either this locator or `locator`, in
    /// document order without duplicates (ADR 0085).
    #[must_use]
    pub fn or(&self, locator: &Self) -> Self {
        self.with_step(LocatorStep::Or {
            locator: Box::new(locator.id().query()),
        })
    }

    /// Picks the first matched element (index 0), or none if empty (ADR 0085).
    #[must_use]
    pub fn first(&self) -> Self {
        self.with_step(LocatorStep::First)
    }

    /// Picks the last matched element, or none if empty (ADR 0085).
    #[must_use]
    pub fn last(&self) -> Self {
        self.with_step(LocatorStep::Last)
    }

    /// Picks the element at zero-based `index` (negative counts from the end;
    /// ADR 0085).
    #[must_use]
    pub fn nth(&self, index: i64) -> Self {
        self.with_step(LocatorStep::Nth { index })
    }

    /// Resolves every current match immediately, without waiting and without a
    /// timeout, returning one `nth(i)` locator per match from `count()`
    /// (ADR 0085).
    ///
    /// # Errors
    ///
    /// Once sent, `closed` when its handle or the Connection is closed, the
    /// engine's error, and `internal` when its answer does not fit its type.
    pub fn all(&self) -> Query<Vec<Self>, LocatorQueryParams> {
        let this = self.clone();
        self.count().map(move |count| {
            (0..count)
                .map(|index| this.nth(i64::try_from(index).unwrap_or(i64::MAX)))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::catalog::ErrorGroup;
    use goodfetch_protocol::page::pause::PauseUntil;
    use goodfetch_protocol::page::{
        AriaRole, Locator as WireLocator, LocatorBy, LocatorRegex, LocatorStep, LocatorText, PageId,
    };

    use super::{LocatorFilterOptions, RoleOptions, TextMatch, TextOptions, pause_until_from_wire};

    fn assert_pause_until_refused(wire: &WireLocator) {
        let err = pause_until_from_wire(wire).unwrap_err();
        assert_eq!(err.code().as_str(), "invalid_params", "{err:?}");
        assert_eq!(err.group(), ErrorGroup::Program, "{err:?}");
        assert!(!err.retryable(), "{err:?}");
        assert_eq!(err.operation(), Some("page.pause"), "{err:?}");
        assert!(err.fix().is_some(), "{err:?}");
    }

    #[test]
    fn pause_until_accepts_plain_css_and_xpath_selectors() {
        let css = WireLocator::new(PageId("p-1".to_owned()), "#dashboard-ready");
        assert_eq!(
            pause_until_from_wire(&css).unwrap(),
            PauseUntil::Visible {
                selector: "#dashboard-ready".to_owned(),
            }
        );

        let xpath = WireLocator::new(PageId("p-1".to_owned()), "//div[@id='ready']");
        assert_eq!(
            pause_until_from_wire(&xpath).unwrap(),
            PauseUntil::Visible {
                selector: "//div[@id='ready']".to_owned(),
            }
        );
    }

    #[test]
    fn pause_until_rejects_semantic_chained_and_empty_locators() {
        let semantic = WireLocator::by(
            PageId("p-1".to_owned()),
            RoleOptions::default().into_by(AriaRole::Button),
        );
        assert_pause_until_refused(&semantic);

        let first = WireLocator {
            page_id: PageId("p-1".to_owned()),
            selector: "#form".to_owned(),
            by: None,
            steps: vec![LocatorStep::First],
        };
        assert_pause_until_refused(&first);

        let filtered = WireLocator {
            page_id: PageId("p-1".to_owned()),
            selector: "#form".to_owned(),
            by: None,
            steps: vec![LocatorFilterOptions::default().visible(true).into_step()],
        };
        assert_pause_until_refused(&filtered);

        let empty = WireLocator::new(PageId("p-1".to_owned()), "");
        assert_pause_until_refused(&empty);

        let spaces = WireLocator::new(PageId("p-1".to_owned()), "   ");
        assert_pause_until_refused(&spaces);

        let tabs_and_newlines = WireLocator::new(PageId("p-1".to_owned()), "\t\n");
        assert_pause_until_refused(&tabs_and_newlines);
    }

    #[test]
    fn text_match_converts_strings_and_regexes() {
        assert_eq!(
            TextMatch::from("Save").into_wire(),
            LocatorText::Text("Save".to_owned())
        );
        assert_eq!(
            TextMatch::from(String::from("Cancel")).into_wire(),
            LocatorText::Text("Cancel".to_owned())
        );
        assert_eq!(
            TextMatch::regex("^Save$").into_wire(),
            LocatorText::Regex(LocatorRegex {
                pattern: "^Save$".to_owned(),
                flags: None,
            })
        );
        assert_eq!(
            TextMatch::regex_with_flags("save", "i").into_wire(),
            LocatorText::Regex(LocatorRegex {
                pattern: "save".to_owned(),
                flags: Some("i".to_owned()),
            })
        );
        assert_eq!(
            TextMatch::regex_with_flags("save", "").into_wire(),
            LocatorText::Regex(LocatorRegex {
                pattern: "save".to_owned(),
                flags: None,
            })
        );
        assert_eq!(
            TextMatch::from(LocatorRegex {
                pattern: "ok".to_owned(),
                flags: Some("m".to_owned()),
            })
            .into_wire(),
            LocatorText::Regex(LocatorRegex {
                pattern: "ok".to_owned(),
                flags: Some("m".to_owned()),
            })
        );
    }

    #[test]
    fn role_text_and_filter_options_build_expected_wire_values() {
        let role = RoleOptions::default()
            .name(TextMatch::regex_with_flags("save", "i"))
            .exact(true)
            .checked(false)
            .disabled(false)
            .expanded(true)
            .include_hidden(true)
            .level(2)
            .pressed(false)
            .selected(true)
            .into_by(AriaRole::Button);
        assert_eq!(
            role,
            LocatorBy::Role {
                role: AriaRole::Button,
                name: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "save".to_owned(),
                    flags: Some("i".to_owned()),
                })),
                exact: Some(true),
                checked: Some(false),
                disabled: Some(false),
                expanded: Some(true),
                include_hidden: Some(true),
                level: Some(2),
                pressed: Some(false),
                selected: Some(true),
            }
        );

        assert_eq!(TextOptions::default().exact(true).exact, Some(true));

        let step = LocatorFilterOptions::default()
            .has_text("Active")
            .has_not_text(TextMatch::regex_with_flags("archived", "i"))
            .visible(true)
            .into_step();
        assert_eq!(
            step,
            LocatorStep::Filter {
                has_text: Some(LocatorText::Text("Active".to_owned())),
                has_not_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "archived".to_owned(),
                    flags: Some("i".to_owned()),
                })),
                has: None,
                has_not: None,
                visible: Some(true),
            }
        );
    }
}
