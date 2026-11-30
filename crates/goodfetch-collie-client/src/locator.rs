//! Playwright-style locator constructors, declarative filters, select-option
//! inputs and Secret placeholders (ADRs 0081, 0085 and 0092).
//!
//! Building and composing locators never talks to the engine: every method
//! produces a wire [`goodfetch_protocol::page::Locator`] value that the engine
//! resolves in one page evaluation when an action, read or wait runs.

use std::fmt;

use goodfetch_protocol::page::actions::SelectOption;
use goodfetch_protocol::page::{
    AriaRole, Locator as WireLocator, LocatorBy, LocatorQuery, LocatorRegex, LocatorStep,
    LocatorText, PageId,
};

/// Text or regular expression matched where no `exact` flag exists on the
/// wire: [`Filter::has_text`], [`Filter::has_not_text`], `get_by_test_id`, and
/// [`ByRole::name`] (where [`ByRole::exact`] controls exactness) (ADRs 0081 and
/// 0085).
///
/// Accepts `&str`, `String`, `&String`, [`TextPattern::regex`], or
/// [`TextPattern::regex_with_flags`], and intentionally has no `exact()`
/// constructor so callers cannot pass an `exact` flag that the wire schema
/// would silently discard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextPattern {
    text: LocatorText,
}

impl TextPattern {
    /// Matches against a regular expression evaluated in the engine (ADR 0081).
    #[must_use]
    pub fn regex(pattern: impl Into<String>) -> Self {
        Self {
            text: LocatorText::Regex(LocatorRegex {
                pattern: pattern.into(),
                flags: None,
            }),
        }
    }

    /// Matches against a regular expression with flags (`i`, `m`, `s`, `u`)
    /// evaluated in the engine (ADR 0081).
    #[must_use]
    pub fn regex_with_flags(pattern: impl Into<String>, flags: impl Into<String>) -> Self {
        let flags = flags.into();
        Self {
            text: LocatorText::Regex(LocatorRegex {
                pattern: pattern.into(),
                flags: (!flags.is_empty()).then_some(flags),
            }),
        }
    }

    pub(crate) fn into_wire(self) -> LocatorText {
        self.text
    }
}

impl From<&str> for TextPattern {
    fn from(text: &str) -> Self {
        Self {
            text: LocatorText::Text(text.to_owned()),
        }
    }
}

impl From<String> for TextPattern {
    fn from(text: String) -> Self {
        Self {
            text: LocatorText::Text(text),
        }
    }
}

impl From<&String> for TextPattern {
    fn from(text: &String) -> Self {
        Self::from(text.as_str())
    }
}

/// Text matched by a text-matching locator constructor (`get_by_text`,
/// `get_by_label`, `get_by_placeholder`, `get_by_alt_text`, `get_by_title`)
/// (ADRs 0081 and 0085).
///
/// A `&str` or `String` matches as a case-insensitive substring after
/// whitespace normalization; [`TextMatch::exact`] matches the whole normalized
/// text case-sensitively; [`TextMatch::regex`] and
/// [`TextMatch::regex_with_flags`] run in the engine in the `regex` crate's
/// syntax (`pattern_unsupported` on unsupported constructs such as
/// look-around).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMatch {
    text: LocatorText,
    exact: Option<bool>,
}

impl TextMatch {
    /// Matches the whole normalized text case-sensitively (`exact: true`).
    #[must_use]
    pub fn exact(text: impl Into<String>) -> Self {
        Self {
            text: LocatorText::Text(text.into()),
            exact: Some(true),
        }
    }

    /// Matches against a regular expression evaluated in the engine (ADR 0081).
    #[must_use]
    pub fn regex(pattern: impl Into<String>) -> Self {
        Self {
            text: LocatorText::Regex(LocatorRegex {
                pattern: pattern.into(),
                flags: None,
            }),
            exact: None,
        }
    }

    /// Matches against a regular expression with flags (`i`, `m`, `s`, `u`)
    /// evaluated in the engine (ADR 0081).
    #[must_use]
    pub fn regex_with_flags(pattern: impl Into<String>, flags: impl Into<String>) -> Self {
        let flags = flags.into();
        Self {
            text: LocatorText::Regex(LocatorRegex {
                pattern: pattern.into(),
                flags: (!flags.is_empty()).then_some(flags),
            }),
            exact: None,
        }
    }

    pub(crate) fn into_wire(self) -> (LocatorText, Option<bool>) {
        (self.text, self.exact)
    }
}

impl From<TextPattern> for TextMatch {
    fn from(pattern: TextPattern) -> Self {
        Self {
            text: pattern.text,
            exact: None,
        }
    }
}

impl From<&str> for TextMatch {
    fn from(text: &str) -> Self {
        Self {
            text: LocatorText::Text(text.to_owned()),
            exact: None,
        }
    }
}

impl From<String> for TextMatch {
    fn from(text: String) -> Self {
        Self {
            text: LocatorText::Text(text),
            exact: None,
        }
    }
}

impl From<&String> for TextMatch {
    fn from(text: &String) -> Self {
        Self::from(text.as_str())
    }
}

/// An ARIA role and optional accessible-name / state filters passed to
/// `get_by_role` (ADR 0085).
///
/// Built from an [`AriaRole`] directly (`page.get_by_role(AriaRole::Button)`)
/// or with [`ByRole::new`] to add filters:
/// `page.get_by_role(ByRole::new(AriaRole::Button).name("Search"))`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ByRole {
    role: AriaRole,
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

impl ByRole {
    /// Starts a role matcher for `role` with no extra filters.
    #[must_use]
    pub const fn new(role: AriaRole) -> Self {
        Self {
            role,
            name: None,
            exact: None,
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        }
    }

    /// Filters by accessible name (substring or regex via
    /// [`TextPattern::regex`]); pair with [`ByRole::exact`] for exact matching.
    #[must_use]
    pub fn name(mut self, name: impl Into<TextPattern>) -> Self {
        self.name = Some(name.into().into_wire());
        self
    }

    /// Sets whether `name` matches the whole normalized accessible name
    /// case-sensitively.
    #[must_use]
    pub const fn exact(mut self, exact: bool) -> Self {
        self.exact = Some(exact);
        self
    }

    /// Filters by checked state (`checkbox`, `radio`, `switch`, …).
    #[must_use]
    pub const fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    /// Filters by disabled state (`:disabled` or `aria-disabled="true"`).
    #[must_use]
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = Some(disabled);
        self
    }

    /// Filters by `aria-expanded` (or `<details open>` for `<summary>`).
    #[must_use]
    pub const fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = Some(expanded);
        self
    }

    /// When `true`, includes elements normally hidden from the accessibility
    /// tree.
    #[must_use]
    pub const fn include_hidden(mut self, include_hidden: bool) -> Self {
        self.include_hidden = Some(include_hidden);
        self
    }

    /// Filters headings by level (`h1`–`h6` or `aria-level`).
    #[must_use]
    pub const fn level(mut self, level: u32) -> Self {
        self.level = Some(level);
        self
    }

    /// Filters by `aria-pressed`.
    #[must_use]
    pub const fn pressed(mut self, pressed: bool) -> Self {
        self.pressed = Some(pressed);
        self
    }

    /// Filters by selected state (`<option selected>` or `aria-selected`).
    #[must_use]
    pub const fn selected(mut self, selected: bool) -> Self {
        self.selected = Some(selected);
        self
    }

    pub(crate) fn into_wire(self) -> LocatorBy {
        LocatorBy::Role {
            role: self.role,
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

impl From<AriaRole> for ByRole {
    fn from(role: AriaRole) -> Self {
        Self::new(role)
    }
}

/// Declarative filter passed to `locator.filter(...)`, resolved in the engine
/// in one page evaluation (ADR 0085).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    has_text: Option<LocatorText>,
    has_not_text: Option<LocatorText>,
    has: Option<Box<LocatorQuery>>,
    has_not: Option<Box<LocatorQuery>>,
    visible: Option<bool>,
}

impl Filter {
    /// An empty filter; chain conditions onto it before passing to `filter()`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps only elements whose normalized text matches `text` (substring or
    /// regex via [`TextPattern`]).
    #[must_use]
    pub fn has_text(mut self, text: impl Into<TextPattern>) -> Self {
        self.has_text = Some(text.into().into_wire());
        self
    }

    /// Excludes elements whose normalized text matches `text` (substring or
    /// regex via [`TextPattern`]).
    #[must_use]
    pub fn has_not_text(mut self, text: impl Into<TextPattern>) -> Self {
        self.has_not_text = Some(text.into().into_wire());
        self
    }

    /// Keeps only elements containing at least one match of `locator`.
    #[must_use]
    pub fn has(mut self, locator: &impl AsRef<WireLocator>) -> Self {
        self.has = Some(Box::new(locator.as_ref().query()));
        self
    }

    /// Excludes elements containing any match of `locator`.
    #[must_use]
    pub fn has_not(mut self, locator: &impl AsRef<WireLocator>) -> Self {
        self.has_not = Some(Box::new(locator.as_ref().query()));
        self
    }

    /// When `true`, keeps only visible elements; when `false`, keeps only
    /// hidden elements.
    #[must_use]
    pub const fn visible(mut self, visible: bool) -> Self {
        self.visible = Some(visible);
        self
    }

    pub(crate) fn into_step(self) -> LocatorStep {
        LocatorStep::Filter {
            has_text: self.has_text,
            has_not_text: self.has_not_text,
            has: self.has,
            has_not: self.has_not,
            visible: self.visible,
        }
    }
}

/// One or more `<option>` matchers passed to `locator.select_option` (ADR 0085).
///
/// Accepts a single value string (`"inspirational"`), a [`SelectOption`]
/// (`SelectOption::label("Cleo Marsh")`, `SelectOption::index(0)`), or a list
/// of either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOptions(Vec<SelectOption>);

impl SelectOptions {
    pub(crate) fn into_vec(self) -> Vec<SelectOption> {
        self.0
    }
}

impl From<&str> for SelectOptions {
    fn from(value: &str) -> Self {
        Self(vec![SelectOption::value(value)])
    }
}

impl From<String> for SelectOptions {
    fn from(value: String) -> Self {
        Self(vec![SelectOption::value(value)])
    }
}

impl From<&String> for SelectOptions {
    fn from(value: &String) -> Self {
        Self::from(value.as_str())
    }
}

impl From<SelectOption> for SelectOptions {
    fn from(option: SelectOption) -> Self {
        Self(vec![option])
    }
}

impl From<Vec<SelectOption>> for SelectOptions {
    fn from(options: Vec<SelectOption>) -> Self {
        Self(options)
    }
}

impl From<Vec<&str>> for SelectOptions {
    fn from(values: Vec<&str>) -> Self {
        Self(values.into_iter().map(SelectOption::value).collect())
    }
}

impl From<Vec<String>> for SelectOptions {
    fn from(values: Vec<String>) -> Self {
        Self(values.into_iter().map(SelectOption::value).collect())
    }
}

impl From<&[SelectOption]> for SelectOptions {
    fn from(options: &[SelectOption]) -> Self {
        Self(options.to_vec())
    }
}

impl From<&[&str]> for SelectOptions {
    fn from(values: &[&str]) -> Self {
        Self(values.iter().copied().map(SelectOption::value).collect())
    }
}

impl<T: Into<SelectOption>, const N: usize> From<[T; N]> for SelectOptions {
    fn from(values: [T; N]) -> Self {
        Self(values.into_iter().map(Into::into).collect())
    }
}

/// A named Secret placeholder passed to positions that accept Secrets, such as
/// `locator.fill` and `locator.press_sequentially` (ADR 0092).
///
/// Holds only the placeholder's name, never a Secret value, and intentionally
/// does not implement `serde::Serialize` so it cannot cross into arbitrary
/// JSON positions like `evaluate` at compile time.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretPlaceholder {
    name: String,
}

impl SecretPlaceholder {
    /// The placeholder's name, matching a `secrets.<name>` binding.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Debug for SecretPlaceholder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("SecretPlaceholder")
            .field(&self.name)
            .finish()
    }
}

/// Builds a [`SecretPlaceholder`] naming the bound Secret `name` (ADR 0092).
///
/// Pass the returned placeholder to `locator.fill` or
/// `locator.press_sequentially`; the engine resolves it at the moment of use
/// only on the placeholder's bound domains.
#[must_use]
pub fn secret(name: impl Into<String>) -> SecretPlaceholder {
    SecretPlaceholder { name: name.into() }
}

/// Text input for `locator.fill` and `locator.press_sequentially`: either a
/// literal string or a [`SecretPlaceholder`] (ADRs 0085 and 0092).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    secret: Option<String>,
}

impl TextInput {
    pub(crate) fn into_wire(self) -> (String, Option<String>) {
        (self.text, self.secret)
    }
}

impl From<&str> for TextInput {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            secret: None,
        }
    }
}

impl From<String> for TextInput {
    fn from(text: String) -> Self {
        Self { text, secret: None }
    }
}

impl From<&String> for TextInput {
    fn from(text: &String) -> Self {
        Self::from(text.as_str())
    }
}

impl From<SecretPlaceholder> for TextInput {
    fn from(placeholder: SecretPlaceholder) -> Self {
        Self {
            text: String::new(),
            secret: Some(placeholder.name),
        }
    }
}

impl From<&SecretPlaceholder> for TextInput {
    fn from(placeholder: &SecretPlaceholder) -> Self {
        Self {
            text: String::new(),
            secret: Some(placeholder.name.clone()),
        }
    }
}

pub(crate) fn by_text(text: TextMatch) -> LocatorBy {
    let (text, exact) = text.into_wire();
    LocatorBy::Text { text, exact }
}

pub(crate) fn by_label(text: TextMatch) -> LocatorBy {
    let (text, exact) = text.into_wire();
    LocatorBy::Label { text, exact }
}

pub(crate) fn by_placeholder(text: TextMatch) -> LocatorBy {
    let (text, exact) = text.into_wire();
    LocatorBy::Placeholder { text, exact }
}

pub(crate) fn by_alt_text(text: TextMatch) -> LocatorBy {
    let (text, exact) = text.into_wire();
    LocatorBy::AltText { text, exact }
}

pub(crate) fn by_title(text: TextMatch) -> LocatorBy {
    let (text, exact) = text.into_wire();
    LocatorBy::Title { text, exact }
}

pub(crate) fn by_test_id(test_id: TextPattern) -> LocatorBy {
    LocatorBy::TestId {
        test_id: test_id.into_wire(),
    }
}

pub(crate) fn page_by(page_id: PageId, by: LocatorBy) -> WireLocator {
    WireLocator::by(page_id, by)
}

pub(crate) fn child_selector(parent: &WireLocator, selector: impl Into<String>) -> WireLocator {
    with_step(
        parent,
        LocatorStep::Locator {
            locator: Box::new(LocatorQuery::new(selector)),
        },
    )
}

pub(crate) fn child_by(parent: &WireLocator, by: LocatorBy) -> WireLocator {
    with_step(
        parent,
        LocatorStep::Locator {
            locator: Box::new(LocatorQuery::by(by)),
        },
    )
}

pub(crate) fn with_filter(parent: &WireLocator, filter: Filter) -> WireLocator {
    with_step(parent, filter.into_step())
}

pub(crate) fn with_and(parent: &WireLocator, other: &WireLocator) -> WireLocator {
    with_step(
        parent,
        LocatorStep::And {
            locator: Box::new(other.query()),
        },
    )
}

pub(crate) fn with_or(parent: &WireLocator, other: &WireLocator) -> WireLocator {
    with_step(
        parent,
        LocatorStep::Or {
            locator: Box::new(other.query()),
        },
    )
}

pub(crate) fn with_first(parent: &WireLocator) -> WireLocator {
    with_step(parent, LocatorStep::First)
}

pub(crate) fn with_last(parent: &WireLocator) -> WireLocator {
    with_step(parent, LocatorStep::Last)
}

pub(crate) fn with_nth(parent: &WireLocator, index: i64) -> WireLocator {
    with_step(parent, LocatorStep::Nth { index })
}

fn with_step(parent: &WireLocator, step: LocatorStep) -> WireLocator {
    let mut composed = parent.clone();
    composed.steps.push(step);
    composed
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Wire encoding of `TextInput`, `TextMatch`, `TextPattern`, and `by_test_id`
    /// matches the protocol schema.
    ///
    /// Covers: story:11-78, story:11-80
    #[test]
    fn wire_encoding_preserves_text_and_secret_inputs() {
        let owned = String::from("borrowed");
        assert_eq!(
            TextInput::from("plain").into_wire(),
            ("plain".to_owned(), None)
        );
        assert_eq!(
            TextInput::from(String::from("owned")).into_wire(),
            ("owned".to_owned(), None)
        );
        assert_eq!(
            TextInput::from(&owned).into_wire(),
            ("borrowed".to_owned(), None)
        );
        let placeholder = secret("account_pw");
        assert_eq!(
            TextInput::from(&placeholder).into_wire(),
            (String::new(), Some("account_pw".to_owned()))
        );
        assert_eq!(
            TextInput::from(placeholder).into_wire(),
            (String::new(), Some("account_pw".to_owned()))
        );

        assert_eq!(
            TextMatch::exact("Search").into_wire(),
            (LocatorText::Text("Search".to_owned()), Some(true))
        );
        assert_eq!(
            TextMatch::from("Search").into_wire(),
            (LocatorText::Text("Search".to_owned()), None)
        );
        assert_eq!(
            TextMatch::regex("^Search$").into_wire(),
            (
                LocatorText::Regex(LocatorRegex {
                    pattern: "^Search$".to_owned(),
                    flags: None,
                }),
                None
            )
        );
        assert_eq!(
            TextMatch::regex_with_flags("Search", "im").into_wire(),
            (
                LocatorText::Regex(LocatorRegex {
                    pattern: "Search".to_owned(),
                    flags: Some("im".to_owned()),
                }),
                None
            )
        );
        assert_eq!(
            TextMatch::regex_with_flags("Search", "").into_wire(),
            (
                LocatorText::Regex(LocatorRegex {
                    pattern: "Search".to_owned(),
                    flags: None,
                }),
                None
            )
        );

        let pattern = TextPattern::regex_with_flags("cleo", "i");
        assert_eq!(
            TextMatch::from(pattern.clone()).into_wire(),
            (
                LocatorText::Regex(LocatorRegex {
                    pattern: "cleo".to_owned(),
                    flags: Some("i".to_owned()),
                }),
                None
            )
        );
        assert_eq!(
            serde_json::to_value(by_test_id(pattern)).unwrap(),
            json!({
                "kind": "test_id",
                "test_id": { "pattern": "cleo", "flags": "i" }
            })
        );
    }

    /// Wire encoding of `ByRole`, `Filter`, and `SelectOptions` matches the
    /// protocol schema.
    ///
    /// Covers: story:11-78, story:11-80
    #[test]
    fn wire_encoding_preserves_role_filter_and_select_options() {
        let role = ByRole::new(AriaRole::Heading)
            .name(TextPattern::regex_with_flags("^Top$", "i"))
            .exact(true)
            .checked(false)
            .disabled(false)
            .expanded(true)
            .include_hidden(true)
            .level(2)
            .pressed(false)
            .selected(true);
        assert_eq!(
            serde_json::to_value(role.into_wire()).unwrap(),
            json!({
                "kind": "role",
                "role": "heading",
                "name": { "pattern": "^Top$", "flags": "i" },
                "exact": true,
                "checked": false,
                "disabled": false,
                "expanded": true,
                "include_hidden": true,
                "level": 2,
                "pressed": false,
                "selected": true
            })
        );

        let filter = Filter::new()
            .has_text("quote")
            .has_not_text(TextPattern::regex("draft"))
            .visible(true);
        assert_eq!(
            serde_json::to_value(filter.into_step()).unwrap(),
            json!({
                "kind": "filter",
                "has_text": "quote",
                "has_not_text": { "pattern": "draft" },
                "visible": true
            })
        );

        assert_eq!(
            SelectOptions::from("inspirational").into_vec(),
            vec![SelectOption::value("inspirational")]
        );
        assert_eq!(
            SelectOptions::from(SelectOption::label("Cleo Marsh")).into_vec(),
            vec![SelectOption::label("Cleo Marsh")]
        );
        assert_eq!(
            SelectOptions::from([SelectOption::index(0), SelectOption::value("a")]).into_vec(),
            vec![SelectOption::index(0), SelectOption::value("a")]
        );
    }
}
