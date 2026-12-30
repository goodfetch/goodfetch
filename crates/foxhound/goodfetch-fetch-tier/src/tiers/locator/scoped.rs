//! CSS `:scope` selector compilation and matching against a `dom_query` tree
//! (ADRs 0085, 0093, 0140).
//!
//! `dom_query::Matcher` never sets `MatchingContext::scope_element` and reports
//! `is_root()` as `is_document()`, so `:scope` selectors always return empty on
//! document tiers. When a CSS selector references `:scope`, this module parses
//! it with `selectors` directly (cached on `CountedWork`) and evaluates it with
//! `ctx.scope_element` bound to the scoped element (or `None` at document root,
//! where `is_root()` matches the document element `<html>`).

use std::fmt;
use std::sync::Arc;

use cssparser::{CowRcStr, ParseError, SourceLocation, ToCss};
use dom_query::NodeRef;
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_engine::CallError;
use goodfetch_page::locator::unparsed;
use selectors::attr::{AttrSelectorOperation, CaseSensitivity, NamespaceConstraint};
use selectors::context::{MatchingContext, MatchingForInvalidation, SelectorCaches};
use selectors::matching::{
    self, ElementSelectorFlags, MatchingMode, NeedsSelectorFlags, QuirksMode,
};
use selectors::parser::{self, ParseRelative, SelectorImpl, SelectorList, SelectorParseErrorKind};
use selectors::{Element, OpaqueElement};

type DomImpl = <NodeRef<'static> as Element>::Impl;

/// Whether `selector` references the `:scope` pseudo-class at any depth
/// outside quoted strings or attribute selector brackets.
pub(in crate::tiers) fn has_scope_pseudo(selector: &str) -> bool {
    let mut input = cssparser::ParserInput::new(selector);
    contains_scope(&mut cssparser::Parser::new(&mut input))
}

fn contains_scope(parser: &mut cssparser::Parser<'_, '_>) -> bool {
    let mut found = false;
    let mut colons = 0u8;
    while let Ok(token) = parser.next_including_whitespace_and_comments() {
        match token {
            cssparser::Token::Colon => {
                colons = colons.saturating_add(1);
            }
            cssparser::Token::Ident(name) => {
                if colons == 1 && name.eq_ignore_ascii_case("scope") {
                    found = true;
                }
                colons = 0;
            }
            cssparser::Token::Function(_)
            | cssparser::Token::ParenthesisBlock
            | cssparser::Token::CurlyBracketBlock => {
                colons = 0;
                let nested: Result<bool, ParseError<'_, ()>> =
                    parser.parse_nested_block(|inner| Ok(contains_scope(inner)));
                found |= nested.unwrap_or(false);
            }
            _ => {
                colons = 0;
            }
        }
    }
    found
}

/// A compiled CSS selector list that supports `:scope` against `dom_query`
/// nodes, cached in `CountedWork::built` under [`Row::PageSelectorCompilations`].
#[derive(Clone, Debug)]
pub(super) struct ScopedSelector {
    list: SelectorList<ScopedImpl>,
}

impl ScopedSelector {
    /// Compiles `selector` through `work`'s bounded cache so repeated calls on
    /// the same selector incur zero extra compilations (`F1.selector_compilations`).
    pub(super) fn compile(selector: &str, work: &CountedWork) -> Result<Arc<Self>, CallError> {
        work.built::<Self>(Row::PageSelectorCompilations, selector, || {
            Self::parse(selector)
        })
        .ok_or_else(|| unparsed(Some(selector), &format!("`{selector}` is no CSS selector")))
    }

    fn parse(selector: &str) -> Option<Self> {
        let mut input = cssparser::ParserInput::new(selector);
        let mut parser = cssparser::Parser::new(&mut input);
        SelectorList::parse(&ScopedParser, &mut parser, ParseRelative::No)
            .ok()
            .map(|list| Self { list })
    }

    /// Evaluates this selector in document order: over all elements in `tree`
    /// when `scope` is `None`, or strictly over element descendants of `scope`
    /// with `:scope` bound to `scope` (matching DOM `element.querySelectorAll`).
    pub(super) fn select<'a>(
        &self,
        tree: &'a ParsedHtml,
        scope: Option<NodeRef<'a>>,
    ) -> Vec<NodeRef<'a>> {
        let mut caches = SelectorCaches::default();
        let mut ctx = MatchingContext::new(
            MatchingMode::Normal,
            None,
            &mut caches,
            QuirksMode::NoQuirks,
            NeedsSelectorFlags::No,
            MatchingForInvalidation::No,
        );
        ctx.scope_element = scope.map(|el| ScopedNode(el).opaque());
        let root = scope.unwrap_or_else(|| tree.root());
        root.descendants_it()
            .filter(NodeRef::is_element)
            .filter(|node| {
                matching::matches_selector_list(&self.list, &ScopedNode(*node), &mut ctx)
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScopedImpl;

impl SelectorImpl for ScopedImpl {
    type ExtraMatchingData<'a> = ();
    type AttrValue = <DomImpl as SelectorImpl>::AttrValue;
    type Identifier = <DomImpl as SelectorImpl>::Identifier;
    type LocalName = <DomImpl as SelectorImpl>::LocalName;
    type NamespaceUrl = <DomImpl as SelectorImpl>::NamespaceUrl;
    type NamespacePrefix = <DomImpl as SelectorImpl>::NamespacePrefix;
    type BorrowedLocalName = <DomImpl as SelectorImpl>::BorrowedLocalName;
    type BorrowedNamespaceUrl = <DomImpl as SelectorImpl>::BorrowedNamespaceUrl;
    type NonTSPseudoClass = ScopedPseudoClass;
    type PseudoElement = ScopedPseudoElement;
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ScopedPseudoClass {
    AnyLink,
    Link,
    Visited,
    Active,
    Focus,
    Hover,
    Enabled,
    Disabled,
    Checked,
    Indeterminate,
}

impl ToCss for ScopedPseudoClass {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        dest.write_str(match self {
            Self::AnyLink => ":any-link",
            Self::Link => ":link",
            Self::Visited => ":visited",
            Self::Active => ":active",
            Self::Focus => ":focus",
            Self::Hover => ":hover",
            Self::Enabled => ":enabled",
            Self::Disabled => ":disabled",
            Self::Checked => ":checked",
            Self::Indeterminate => ":indeterminate",
        })
    }
}

impl parser::NonTSPseudoClass for ScopedPseudoClass {
    type Impl = ScopedImpl;

    fn is_active_or_hover(&self) -> bool {
        matches!(self, Self::Active | Self::Hover)
    }

    fn is_user_action_state(&self) -> bool {
        matches!(self, Self::Active | Self::Hover | Self::Focus)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScopedPseudoElement;

impl ToCss for ScopedPseudoElement {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        dest.write_str("")
    }
}

impl parser::PseudoElement for ScopedPseudoElement {
    type Impl = ScopedImpl;

    fn accepts_state_pseudo_classes(&self) -> bool {
        false
    }

    fn valid_after_slotted(&self) -> bool {
        false
    }
}

struct ScopedParser;

impl<'i> parser::Parser<'i> for ScopedParser {
    type Impl = ScopedImpl;
    type Error = SelectorParseErrorKind<'i>;

    fn parse_is_and_where(&self) -> bool {
        true
    }

    fn parse_has(&self) -> bool {
        true
    }

    fn parse_non_ts_pseudo_class(
        &self,
        location: SourceLocation,
        name: CowRcStr<'i>,
    ) -> Result<ScopedPseudoClass, ParseError<'i, Self::Error>> {
        if name.eq_ignore_ascii_case("any-link") {
            Ok(ScopedPseudoClass::AnyLink)
        } else if name.eq_ignore_ascii_case("link") {
            Ok(ScopedPseudoClass::Link)
        } else if name.eq_ignore_ascii_case("visited") {
            Ok(ScopedPseudoClass::Visited)
        } else if name.eq_ignore_ascii_case("active") {
            Ok(ScopedPseudoClass::Active)
        } else if name.eq_ignore_ascii_case("focus") {
            Ok(ScopedPseudoClass::Focus)
        } else if name.eq_ignore_ascii_case("hover") {
            Ok(ScopedPseudoClass::Hover)
        } else if name.eq_ignore_ascii_case("enabled") {
            Ok(ScopedPseudoClass::Enabled)
        } else if name.eq_ignore_ascii_case("disabled") {
            Ok(ScopedPseudoClass::Disabled)
        } else if name.eq_ignore_ascii_case("checked") {
            Ok(ScopedPseudoClass::Checked)
        } else if name.eq_ignore_ascii_case("indeterminate") {
            Ok(ScopedPseudoClass::Indeterminate)
        } else {
            Err(
                location.new_custom_error(SelectorParseErrorKind::UnsupportedPseudoClassOrElement(
                    name,
                )),
            )
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ScopedNode<'a>(NodeRef<'a>);

impl Element for ScopedNode<'_> {
    type Impl = ScopedImpl;

    fn opaque(&self) -> OpaqueElement {
        <NodeRef<'_> as Element>::opaque(&self.0)
    }

    fn parent_element(&self) -> Option<Self> {
        self.0.parent().filter(NodeRef::is_element).map(Self)
    }

    fn parent_node_is_shadow_root(&self) -> bool {
        false
    }

    fn containing_shadow_host(&self) -> Option<Self> {
        None
    }

    fn is_pseudo_element(&self) -> bool {
        false
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        <NodeRef<'_> as Element>::prev_sibling_element(&self.0).map(Self)
    }

    fn next_sibling_element(&self) -> Option<Self> {
        <NodeRef<'_> as Element>::next_sibling_element(&self.0).map(Self)
    }

    fn first_element_child(&self) -> Option<Self> {
        <NodeRef<'_> as Element>::first_element_child(&self.0).map(Self)
    }

    fn is_html_element_in_html_document(&self) -> bool {
        <NodeRef<'_> as Element>::is_html_element_in_html_document(&self.0)
    }

    fn has_local_name(&self, local_name: &<Self::Impl as SelectorImpl>::BorrowedLocalName) -> bool {
        <NodeRef<'_> as Element>::has_local_name(&self.0, local_name)
    }

    fn has_namespace(&self, ns: &<Self::Impl as SelectorImpl>::BorrowedNamespaceUrl) -> bool {
        <NodeRef<'_> as Element>::has_namespace(&self.0, ns)
    }

    fn is_same_type(&self, other: &Self) -> bool {
        <NodeRef<'_> as Element>::is_same_type(&self.0, &other.0)
    }

    fn attr_matches(
        &self,
        ns: &NamespaceConstraint<&<Self::Impl as SelectorImpl>::NamespaceUrl>,
        local_name: &<Self::Impl as SelectorImpl>::LocalName,
        operation: &AttrSelectorOperation<&<Self::Impl as SelectorImpl>::AttrValue>,
    ) -> bool {
        <NodeRef<'_> as Element>::attr_matches(&self.0, ns, local_name, operation)
    }

    fn match_non_ts_pseudo_class(
        &self,
        pseudo: &<Self::Impl as SelectorImpl>::NonTSPseudoClass,
        _context: &mut MatchingContext<'_, Self::Impl>,
    ) -> bool {
        match pseudo {
            ScopedPseudoClass::AnyLink | ScopedPseudoClass::Link => {
                self.0.has_attr("href")
                    && self.0.node_name().is_some_and(|name| {
                        name.eq_ignore_ascii_case("a")
                            || name.eq_ignore_ascii_case("area")
                            || name.eq_ignore_ascii_case("link")
                    })
            }
            _ => false,
        }
    }

    fn match_pseudo_element(
        &self,
        _pe: &<Self::Impl as SelectorImpl>::PseudoElement,
        _context: &mut MatchingContext<'_, Self::Impl>,
    ) -> bool {
        false
    }

    fn is_link(&self) -> bool {
        false
    }

    fn is_html_slot_element(&self) -> bool {
        <NodeRef<'_> as Element>::is_html_slot_element(&self.0)
    }

    fn has_id(
        &self,
        id: &<Self::Impl as SelectorImpl>::Identifier,
        case_sensitivity: CaseSensitivity,
    ) -> bool {
        <NodeRef<'_> as Element>::has_id(&self.0, id, case_sensitivity)
    }

    fn has_class(
        &self,
        name: &<Self::Impl as SelectorImpl>::LocalName,
        case_sensitivity: CaseSensitivity,
    ) -> bool {
        <NodeRef<'_> as Element>::has_class(&self.0, name, case_sensitivity)
    }

    fn imported_part(
        &self,
        _name: &<Self::Impl as SelectorImpl>::Identifier,
    ) -> Option<<Self::Impl as SelectorImpl>::Identifier> {
        None
    }

    fn is_part(&self, _name: &<Self::Impl as SelectorImpl>::Identifier) -> bool {
        false
    }

    fn is_empty(&self) -> bool {
        <NodeRef<'_> as Element>::is_empty(&self.0)
    }

    fn is_root(&self) -> bool {
        self.parent_element().is_none()
    }

    fn add_element_unique_hashes(&self, _filter: &mut selectors::bloom::BloomFilter) -> bool {
        false
    }

    fn has_custom_state(&self, _name: &<Self::Impl as SelectorImpl>::Identifier) -> bool {
        false
    }

    fn apply_selector_flags(&self, _flags: ElementSelectorFlags) {}
}
