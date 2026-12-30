//! An element's visibility and enabled state as a static document's markup
//! gives them (spec #582's served-call table): hidden by the `hidden`
//! attribute, by an inline `display: none` on it or an ancestor, by the
//! nearest inline `visibility` that says `hidden` or `collapse`, by sitting in
//! the document's head, a `template`, a `script`, a `style` or a `noscript`,
//! or as an `<input type="hidden">`; visible otherwise, when it holds text
//! or an element the browser draws without text, in a document that holds
//! no `<style>` element and no stylesheet `<link>`. A stylesheet's rules
//! are not read, so an element such a document holds, which one of them
//! may hide, is left to the browser, as are an element with nothing to
//! draw, which the browser gives no size, and one inside a closed
//! `details`. Enabled state follows the guard's `:disabled`,
//! `aria-disabled="true"`, and `<label>`-to-control retargeting rules
//! (ADR 0085), leaving custom elements, shadow roots, and multi-match
//! selectors to the browser.

mod disabled;

use disabled::is_disabled;

use dom_query::NodeRef;
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use html5ever::tree_builder::QuirksMode;

/// What the markup says of the one element a selector matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shown {
    /// No element matches.
    Absent,
    /// It is visible.
    Visible,
    /// It is hidden.
    Hidden,
}

/// HTML namespace URI per the HTML Living Standard.
const HTML_NS: &str = "http://www.w3.org/1999/xhtml";

/// SVG namespace URI per the SVG specification.
const SVG_NS: &str = "http://www.w3.org/2000/svg";

/// HTML elements that hide all they hold.
const HIDING: [&str; 7] = [
    "head", "template", "script", "style", "noscript", "title", "datalist",
];

/// HTML elements the browser draws without text of their own (`<svg>` is
/// matched separately in [`SVG_NS`]).
const DRAWN_HTML: [&str; 12] = [
    "img", "input", "video", "canvas", "iframe", "select", "textarea", "button", "object", "embed",
    "hr", "progress",
];

/// Labelable HTML elements matching `check.js`'s `LABELABLE` list (HTML Living
/// Standard §4.10.4; `<input type="hidden">` is excluded for `label.control`).
const LABELABLE: [&str; 7] = [
    "button", "input", "meter", "output", "progress", "select", "textarea",
];

/// HTML elements whose own `disabled` attribute matches `:disabled` (HTML
/// Living Standard §4.16.3).
const DISABLEABLE: [&str; 7] = [
    "button", "input", "select", "textarea", "optgroup", "option", "fieldset",
];

/// Form controls and nested fieldsets disabled by an ancestor
/// `<fieldset disabled>` outside its first child `<legend>` (HTML Living
/// Standard §4.10.16, §4.16.3).
const FIELDSET_DISABLEABLE: [&str; 5] = ["button", "input", "select", "textarea", "fieldset"];

/// Non-functional CSS pseudo-classes that `dom_query 0.28.0` matches identically
/// to Chromium. Every other pseudo-class (`:disabled`, `:enabled`, `:checked`,
/// `:root`, `:scope`, `:empty`, `:link`, `:any-link`, `:only-text`, etc.)
/// diverges or is non-standard and MUST escalate.
const ALLOWED_SIMPLE_PSEUDOS: [&str; 6] = [
    "first-child",
    "last-child",
    "only-child",
    "first-of-type",
    "last-of-type",
    "only-of-type",
];

/// Functional tree-structural `An+B` pseudo-classes that `dom_query 0.28.0`
/// matches identically to Chromium (rejecting `of <selector-list>`).
const ALLOWED_NTH_PSEUDOS: [&str; 4] = [
    "nth-child",
    "nth-last-child",
    "nth-of-type",
    "nth-last-of-type",
];

/// Maximum `:not(...)` nesting depth scanned before failing closed.
const MAX_NOT_DEPTH: usize = 32;

/// Zero-allocation ASCII case-insensitive substring check.
fn contains_ignore_ascii_case(haystack: &str, needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Zero-allocation ASCII uppercase byte check.
fn has_ascii_uppercase(value: &str) -> bool {
    value.as_bytes().iter().any(u8::is_ascii_uppercase)
}

/// Whether `html` contains markup whose static `html5ever` tree (parsed with
/// `scripting_enabled: false` and no shadow DOM) can diverge from Chromium:
/// declarative shadow roots (`shadowrootmode`) or `<noscript>` elements.
fn has_unsupported_markup(html: &str) -> bool {
    contains_ignore_ascii_case(html, b"shadowrootmode")
        || contains_ignore_ascii_case(html, b"<noscript")
}

/// Tracks whether a selector references a token kind (`#id`, `.class`, type
/// selector, or attribute name) and whether any referenced token contains an
/// ASCII uppercase letter.
#[derive(Clone, Copy, Default)]
enum TokenCasing {
    #[default]
    Unused,
    LowercaseOnly,
    HasUppercase,
}

impl TokenCasing {
    fn observe(&mut self, value: &str) {
        if has_ascii_uppercase(value) {
            *self = Self::HasUppercase;
        } else if matches!(self, Self::Unused) {
            *self = Self::LowercaseOnly;
        }
    }

    fn is_used(self) -> bool {
        !matches!(self, Self::Unused)
    }

    fn has_uppercase(self) -> bool {
        matches!(self, Self::HasUppercase)
    }

    fn needs_quirks_escalation(self, document: &ParsedHtml, attr_name: &str) -> bool {
        match self {
            Self::Unused => false,
            Self::HasUppercase => true,
            Self::LowercaseOnly => doc_has_upper_no_ns_attr(document, attr_name),
        }
    }
}

/// Metadata collected while verifying that a CSS selector lies within
/// `dom_query`'s exact Chromium-parity subset.
#[derive(Default)]
struct SelectorScan {
    id: TokenCasing,
    class: TokenCasing,
    type_name: TokenCasing,
    attr_name: TokenCasing,
    has_ns_wildcard: bool,
}

impl SelectorScan {
    /// Whether `document` contains non-HTML (SVG/MathML) elements whose tag or
    /// attribute local names `dom_query` matches case-sensitively while
    /// Chromium matches ASCII case-insensitively in HTML documents.
    fn needs_non_html_escalation(&self, document: &ParsedHtml) -> bool {
        let has_upper_or_wildcard = self.type_name.has_uppercase()
            || self.attr_name.has_uppercase()
            || self.has_ns_wildcard;
        if !has_upper_or_wildcard && !self.type_name.is_used() && !self.attr_name.is_used() {
            return false;
        }
        document.root().descendants_it().any(|node| {
            node.element_ref().is_some_and(|el| {
                if el.name.ns.as_ref() == HTML_NS {
                    return false;
                }
                has_upper_or_wildcard
                    || has_ascii_uppercase(el.name.local.as_ref())
                    || el
                        .attrs
                        .iter()
                        .any(|attr| has_ascii_uppercase(attr.name.local.as_ref()))
            })
        })
    }
}

/// Tracks one comma-separated complex selector while guarding against
/// `dom_query`'s `NodeRef::parent_element() == Some(Document)` bug on `<html>`.
#[derive(Default)]
struct ComplexState {
    compound_idx: usize,
    first_has_elem_guard: bool,
    in_compound: bool,
    pending_ws: bool,
}

impl ComplexState {
    /// Records a simple selector token in the current compound selector,
    /// flushing any pending whitespace as a descendant combinator first.
    fn push_simple(&mut self, is_elem_guard: bool) -> bool {
        if self.pending_ws {
            if self.compound_idx == 0 && !self.first_has_elem_guard {
                return false;
            }
            self.compound_idx += 1;
            self.pending_ws = false;
        }
        self.in_compound = true;
        if self.compound_idx == 0 && is_elem_guard {
            self.first_has_elem_guard = true;
        }
        true
    }

    /// Records an explicit combinator (`>`, `+`, `~`).
    fn push_combinator(&mut self, checks_parent: bool) -> bool {
        if !self.in_compound {
            return false;
        }
        if checks_parent && self.compound_idx == 0 && !self.first_has_elem_guard {
            return false;
        }
        self.compound_idx += 1;
        self.in_compound = false;
        self.pending_ws = false;
        true
    }

    /// Ends the current complex selector at `,` and resets for the next one.
    fn finish_selector(&mut self) -> bool {
        if !self.in_compound {
            return false;
        }
        *self = Self::default();
        true
    }
}

/// Scans an `:nth-*(...)` argument block, rejecting `of <selector-list>` and
/// unexpected tokens before invoking `work.selector`.
fn scan_nth_args(parser: &mut cssparser::Parser<'_, '_>) -> bool {
    let mut saw_token = false;
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            cssparser::Token::WhiteSpace(_) => {}
            cssparser::Token::Ident(name) if name.eq_ignore_ascii_case("of") => return false,
            cssparser::Token::Ident(_)
            | cssparser::Token::Number { .. }
            | cssparser::Token::Dimension { .. }
            | cssparser::Token::Delim('+' | '-') => {
                saw_token = true;
            }
            _ => return false,
        }
    }
    saw_token
}

/// Validates a pseudo-class token immediately following `:`.
fn scan_pseudo(
    parser: &mut cssparser::Parser<'_, '_>,
    scan: &mut SelectorScan,
    depth: usize,
) -> bool {
    match parser.next_including_whitespace() {
        Ok(cssparser::Token::Ident(name)) => ALLOWED_SIMPLE_PSEUDOS
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(name)),
        Ok(cssparser::Token::Function(name)) => {
            if ALLOWED_NTH_PSEUDOS
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(name))
            {
                let nested: Result<bool, cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|inner| Ok(scan_nth_args(inner)));
                nested.unwrap_or(false)
            } else if name.eq_ignore_ascii_case("not") {
                let nested: Result<bool, cssparser::ParseError<'_, ()>> = parser
                    .parse_nested_block(|inner| Ok(scan_selector_list(inner, scan, depth + 1)));
                nested.unwrap_or(false)
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Scans the body of a `[...]` attribute selector, rejecting CSS4 attribute
/// modifier flags other than `i`/`I` (such as `s`/`S`/`\73`, which Chromium
/// rejects with `SyntaxError`), namespace wildcards (`[*|...]`), explicit
/// no-namespace qualifiers (`[|...]`, where Chromium disables HTML ASCII
/// case-insensitive value matching while `selectors` still applies it),
/// undeclared namespace prefixes, and malformed attribute selectors before
/// invoking `work.selector`, while recording attribute-name casing in `scan`.
fn scan_attr_selector(parser: &mut cssparser::Parser<'_, '_>, scan: &mut SelectorScan) -> bool {
    parser.skip_whitespace();
    let Ok(cssparser::Token::Ident(local)) = parser.next_including_whitespace() else {
        return false;
    };
    scan.attr_name.observe(local);
    let after_ident = parser.state();
    if matches!(
        parser.next_including_whitespace(),
        Ok(cssparser::Token::Delim('|'))
    ) {
        return false;
    }
    parser.reset(&after_ident);
    match parser.next() {
        Err(_) => return true,
        Ok(
            cssparser::Token::Delim('=')
            | cssparser::Token::IncludeMatch
            | cssparser::Token::DashMatch
            | cssparser::Token::PrefixMatch
            | cssparser::Token::SubstringMatch
            | cssparser::Token::SuffixMatch,
        ) => {}
        Ok(_) => return false,
    }
    if parser.expect_ident_or_string().is_err() {
        return false;
    }
    match parser.next() {
        Err(_) => true,
        Ok(cssparser::Token::Ident(flag)) => flag.eq_ignore_ascii_case("i"),
        Ok(_) => false,
    }
}

/// Scans a CSS selector list using `next_including_whitespace()` (which skips
/// comments and decodes CSS escapes, matching `selectors`), enforcing the
/// strict pseudo-class allowlist, rejecting unsupported attribute modifiers
/// and namespace wildcards, guarding against `parent_element()` hitting
/// `Document`, and tracking token casing for quirks-mode and non-HTML
/// escalation.
fn scan_selector_list(
    parser: &mut cssparser::Parser<'_, '_>,
    scan: &mut SelectorScan,
    depth: usize,
) -> bool {
    if depth > MAX_NOT_DEPTH {
        return false;
    }
    let mut complex = ComplexState::default();
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            cssparser::Token::WhiteSpace(_) => {
                if complex.in_compound {
                    complex.pending_ws = true;
                }
            }
            cssparser::Token::Comma => {
                if !complex.finish_selector() {
                    return false;
                }
            }
            cssparser::Token::Ident(name) => {
                if !complex.push_simple(true) {
                    return false;
                }
                scan.type_name.observe(name);
            }
            cssparser::Token::SquareBracketBlock => {
                if !complex.push_simple(true) {
                    return false;
                }
                let nested: Result<bool, cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|inner| Ok(scan_attr_selector(inner, scan)));
                if !nested.unwrap_or(false) {
                    return false;
                }
            }
            cssparser::Token::IDHash(id) => {
                if !complex.push_simple(true) {
                    return false;
                }
                scan.id.observe(id);
            }
            cssparser::Token::Delim('.') => {
                if !complex.push_simple(true) {
                    return false;
                }
                let Ok(cssparser::Token::Ident(class)) = parser.next_including_whitespace() else {
                    return false;
                };
                scan.class.observe(class);
            }
            cssparser::Token::Delim('*') => {
                if !complex.push_simple(false) {
                    return false;
                }
                let after_star = parser.state();
                if matches!(
                    parser.next_including_whitespace(),
                    Ok(cssparser::Token::Delim('|'))
                ) {
                    scan.has_ns_wildcard = true;
                } else {
                    parser.reset(&after_star);
                }
            }
            cssparser::Token::Delim('|') => {
                if !complex.push_simple(false) {
                    return false;
                }
            }
            cssparser::Token::Delim('>') => {
                if !complex.push_combinator(true) {
                    return false;
                }
            }
            cssparser::Token::Delim('+' | '~') => {
                if !complex.push_combinator(false) {
                    return false;
                }
            }
            cssparser::Token::Colon => {
                if !complex.push_simple(false) {
                    return false;
                }
                if !scan_pseudo(parser, scan, depth) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    complex.in_compound
}

/// Whether any element in `document` has a no-namespace attribute `attr_name`
/// containing an ASCII uppercase letter.
fn doc_has_upper_no_ns_attr(document: &ParsedHtml, attr_name: &str) -> bool {
    document.root().descendants_it().any(|node| {
        node.element_ref().is_some_and(|el| {
            el.attrs.iter().any(|attr| {
                attr.name.ns.is_empty()
                    && attr.name.local.as_ref() == attr_name
                    && has_ascii_uppercase(attr.value.as_ref())
            })
        })
    })
}

/// Compiles `selector` through `work` only when static markup `html` and
/// `dom_query`'s selector engine match Chromium's `querySelectorAll` with
/// 100% fidelity (ADR 0093); returns `None` to escalate any unsupported
/// markup, pseudo-class, attribute modifier, `Document`-parent combinator,
/// quirks-mode or non-HTML casing ambiguity, or unparsable selector before
/// invoking `work.selector`.
pub(crate) fn exact_matcher(
    (document, html): (&ParsedHtml, &str),
    selector: &str,
    work: &CountedWork,
) -> Option<dom_query::Matcher> {
    if has_unsupported_markup(html) {
        return None;
    }
    let mut input = cssparser::ParserInput::new(selector);
    let mut parser = cssparser::Parser::new(&mut input);
    let mut scan = SelectorScan::default();
    if !scan_selector_list(&mut parser, &mut scan, 0) {
        return None;
    }
    if document.quirks_mode.get() == QuirksMode::Quirks
        && (scan.id.needs_quirks_escalation(document, "id")
            || scan.class.needs_quirks_escalation(document, "class"))
    {
        return None;
    }
    if scan.needs_non_html_escalation(document) {
        return None;
    }
    work.selector(Row::PageSelectorCompilations, selector)
}

/// Whether `node` is an element in the HTML namespace.
fn is_html_element(node: &NodeRef<'_>) -> bool {
    node.qual_name_ref()
        .is_some_and(|name| name.ns.as_ref() == HTML_NS)
}

/// Whether `node` is an HTML-namespace element with exact local name `expected`.
fn is_html_tag(node: &NodeRef<'_>, expected: &str) -> bool {
    node.qual_name_ref()
        .is_some_and(|name| name.ns.as_ref() == HTML_NS && name.local.as_ref() == expected)
}

/// Whether `node` is an SVG-namespace element with exact local name `expected`.
fn is_svg_tag(node: &NodeRef<'_>, expected: &str) -> bool {
    node.qual_name_ref()
        .is_some_and(|name| name.ns.as_ref() == SVG_NS && name.local.as_ref() == expected)
}

/// Whether `node` is an element in any namespace with exact local name
/// `expected` (matching DOM `el.localName`).
fn local_name_eq(node: &NodeRef<'_>, expected: &str) -> bool {
    node.qual_name_ref()
        .is_some_and(|name| name.local.as_ref() == expected)
}

/// Evaluates `f` on `node`'s exact element local name (without lowercasing),
/// returning `default` when `node` is not an element.
fn with_local_name<R>(node: &NodeRef<'_>, default: R, f: impl FnOnce(&str) -> R) -> R {
    node.qual_name_ref()
        .map_or(default, |name| f(name.local.as_ref()))
}

/// Whether `node` is an element with a no-namespace attribute named `name`
/// (avoiding collisions with namespaced foreign attributes like `xlink:role`
/// or `xlink:type`).
fn has_no_ns_attr(node: &NodeRef<'_>, name: &str) -> bool {
    node.element_ref().is_some_and(|el| {
        el.attrs
            .iter()
            .any(|attr| attr.name.ns.is_empty() && attr.name.local.as_ref() == name)
    })
}

/// Evaluates `f` on the value of `node`'s no-namespace attribute `name`.
fn with_no_ns_attr<R>(node: &NodeRef<'_>, name: &str, f: impl FnOnce(&str) -> R) -> Option<R> {
    let el = node.element_ref()?;
    let attr = el
        .attrs
        .iter()
        .find(|attr| attr.name.ns.is_empty() && attr.name.local.as_ref() == name)?;
    Some(f(attr.value.as_ref()))
}

/// Owned value of `node`'s no-namespace attribute `name`, if present.
fn no_ns_attr(node: &NodeRef<'_>, name: &str) -> Option<String> {
    with_no_ns_attr(node, name, str::to_owned)
}

/// Whether `node` is an HTML custom element (HTML namespace with `-` in its
/// local name), which may be form-associated and require JS to inspect.
fn is_html_custom_element(node: &NodeRef<'_>) -> bool {
    node.qual_name_ref()
        .is_some_and(|name| name.ns.as_ref() == HTML_NS && name.local.as_ref().contains('-'))
}

/// Whether `node` is an element the browser draws without text of its own.
fn is_drawn_element(node: &NodeRef<'_>) -> bool {
    node.qual_name_ref().is_some_and(|name| {
        (name.ns.as_ref() == HTML_NS && DRAWN_HTML.contains(&name.local.as_ref()))
            || (name.ns.as_ref() == SVG_NS && name.local.as_ref() == "svg")
    })
}

/// What the markup `html`, whose tree is `document`, says of the element
/// the CSS selector `selector` matches; `None` when it cannot tell: a
/// selector or document outside [`exact_matcher`]'s exact subset, more than
/// one match, whose wait the browser refuses as not strict, or an element
/// whose visibility needs layout or a stylesheet's rules.
pub(crate) fn shown(
    (document, html): (&ParsedHtml, &str),
    selector: &str,
    work: &CountedWork,
) -> Option<Shown> {
    let matcher = exact_matcher((document, html), selector, work)?;
    let selection = document.select_matcher(&matcher);
    let nodes = selection.nodes();
    let element = match nodes {
        [] => return Some(Shown::Absent),
        [element] => element,
        _ => return None,
    };
    let chain: Vec<NodeRef<'_>> = std::iter::once(*element)
        .chain(element.ancestors_it(None))
        .filter(NodeRef::is_element)
        .collect();
    let hidden_input = is_html_tag(element, "input")
        && with_no_ns_attr(element, "type", |kind| kind.eq_ignore_ascii_case("hidden"))
            .unwrap_or(false);
    let hidden = hidden_input
        || chain.iter().any(|node| {
            (is_html_element(node)
                && (has_no_ns_attr(node, "hidden")
                    || with_local_name(node, false, |name| HIDING.contains(&name))))
                || style(node, "display").as_deref() == Some("none")
        })
        || chain
            .iter()
            .find_map(|node| style(node, "visibility"))
            .is_some_and(|visibility| visibility == "hidden" || visibility == "collapse");
    if hidden {
        return Some(Shown::Hidden);
    }
    if chain
        .iter()
        .enumerate()
        .any(|(idx, node)| !(is_html_element(node) || (idx == 0 && is_svg_tag(node, "svg"))))
    {
        return None;
    }
    let in_closed_details = chain
        .iter()
        .skip(1)
        .any(|node| is_html_tag(node, "details") && !has_no_ns_attr(node, "open"));
    let draws = !element.text().trim().is_empty()
        || std::iter::once(*element)
            .chain(element.descendants())
            .any(|node| is_drawn_element(&node));
    (draws && !in_closed_details && !styled(document, work)).then_some(Shown::Visible)
}

/// Whether the unique element `selector` matches in `document` (after
/// following `<label>` to its control) is enabled according to the guard's
/// `:disabled` and `aria-disabled="true"` rules; `Some(false)` when absent or
/// disabled, and `None` when static markup cannot tell (selector or document
/// outside [`exact_matcher`]'s exact subset, multiple matches, non-HTML
/// `contenteditable` inheritance boundary, CSS `user-modify`, or a custom
/// HTML element that may be form-associated).
pub(crate) fn enabled(
    (document, html): (&ParsedHtml, &str),
    selector: &str,
    work: &CountedWork,
) -> Option<bool> {
    let matcher = exact_matcher((document, html), selector, work)?;
    let selection = document.select_matcher(&matcher);
    let element = match selection.nodes() {
        [] => return Some(false),
        [element] => *element,
        _ => return None,
    };
    let control = retarget_label(document, html, element)?;
    is_disabled(control).map(|disabled| !disabled)
}

/// Whether `node` is a native labelable HTML control (`label.control`
/// candidate), excluding `<input type="hidden">` per HTML Living Standard
/// §4.10.4.
fn is_labelable_control(node: &NodeRef<'_>) -> bool {
    let Some(qname) = node.qual_name_ref() else {
        return false;
    };
    if qname.ns.as_ref() != HTML_NS {
        return false;
    }
    let name = qname.local.as_ref();
    if !LABELABLE.contains(&name) {
        return false;
    }
    let is_input = name == "input";
    drop(qname);
    if is_input
        && with_no_ns_attr(node, "type", |kind| kind.eq_ignore_ascii_case("hidden"))
            .unwrap_or(false)
    {
        return false;
    }
    true
}

/// Whether `node` is content-editable (`HTMLElement.prototype.isContentEditable`)
/// according to static `contenteditable` attribute inheritance rules; returns
/// `Some(false)` for non-HTML elements (whose `isContentEditable` is
/// `undefined`) and `None` when CSS `user-modify` is present or inheritance
/// crosses a non-HTML ancestor (`<svg>`, `<foreignObject>`, `<math>`,
/// `<annotation-xml>`).
fn is_content_editable(node: &NodeRef<'_>, html: &str) -> Option<bool> {
    if !is_html_element(node) {
        return Some(false);
    }
    if contains_ignore_ascii_case(html, b"user-modify") {
        return None;
    }
    for current in std::iter::once(*node)
        .chain(node.ancestors_it(None))
        .filter(NodeRef::is_element)
    {
        if !is_html_element(&current) {
            return None;
        }
        if let Some(decision) = with_no_ns_attr(&current, "contenteditable", |value| {
            if value.is_empty()
                || value.eq_ignore_ascii_case("true")
                || value.eq_ignore_ascii_case("plaintext-only")
            {
                Some(true)
            } else if value.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            }
        })
        .flatten()
        {
            return Some(decision);
        }
    }
    Some(false)
}

/// Outcome of resolving `HTMLLabelElement.prototype.control` from static HTML.
enum LabelControl<'a> {
    /// The label's associated native labelable control.
    Control(NodeRef<'a>),
    /// The label has no associated control (`label.control === null`).
    None,
    /// Static markup cannot decide (e.g., a custom HTML element might be
    /// form-associated), so the caller escalates to the browser.
    Unknown,
}

/// Resolves `HTMLLabelElement.prototype.control` for an HTML `<label>` from
/// static HTML. Caller guarantees `is_html_element(&label)`.
fn label_control<'a>(document: &'a ParsedHtml, label: NodeRef<'a>) -> LabelControl<'a> {
    if let Some(for_id) = no_ns_attr(&label, "for") {
        if for_id.is_empty() {
            return LabelControl::None;
        }
        for node in document.root().descendants_it().filter(NodeRef::is_element) {
            if with_no_ns_attr(&node, "id", |id| id == for_id).unwrap_or(false) {
                if is_html_custom_element(&node) {
                    return LabelControl::Unknown;
                }
                return if is_labelable_control(&node) {
                    LabelControl::Control(node)
                } else {
                    LabelControl::None
                };
            }
        }
        return LabelControl::None;
    }
    for node in label.descendants_it().filter(NodeRef::is_element) {
        if is_html_custom_element(&node) {
            return LabelControl::Unknown;
        }
        if is_labelable_control(&node) {
            return LabelControl::Control(node);
        }
    }
    LabelControl::None
}

/// Follows a `<label>`, or a non-interactive descendant inside one, to its
/// associated control, matching `check.js`'s `retargetLabel` (ADR 0085).
fn retarget_label<'a>(
    document: &'a ParsedHtml,
    html: &str,
    element: NodeRef<'a>,
) -> Option<NodeRef<'a>> {
    if local_name_eq(&element, "label") {
        if !is_html_element(&element) {
            return Some(element);
        }
        return match label_control(document, element) {
            LabelControl::Control(control) => Some(control),
            LabelControl::None => Some(element),
            LabelControl::Unknown => None,
        };
    }
    let Some(label) = element
        .ancestors_it(None)
        .filter(NodeRef::is_element)
        .find(|node| local_name_eq(node, "label"))
    else {
        return Some(element);
    };
    if !is_html_element(&label) {
        return Some(element);
    }
    let control = match label_control(document, label) {
        LabelControl::Control(control) => Some(control),
        LabelControl::None => return Some(element),
        LabelControl::Unknown => None,
    };
    if is_html_custom_element(&element) {
        return None;
    }
    if with_local_name(&element, false, |name| {
        LABELABLE.contains(&name) || name == "a"
    }) || has_no_ns_attr(&element, "role")
        || is_content_editable(&element, html)?
    {
        return Some(element);
    }
    let mut current = element.parent();
    while let Some(ancestor) = current {
        if ancestor.id == label.id {
            break;
        }
        if ancestor.is_element() {
            if is_html_custom_element(&ancestor) {
                return None;
            }
            if with_local_name(&ancestor, false, |name| {
                LABELABLE.contains(&name) || name == "a"
            }) || is_content_editable(&ancestor, html)?
            {
                return Some(element);
            }
        }
        current = ancestor.parent();
    }
    control
}

/// The selectors [`shown`] matches beside its own, which
/// [`compile_selectors`] keeps.
const SELECTORS: [&str; 2] = ["style", "link[rel]"];

/// Compiles into the engine's cache on `work` the selectors a handler's
/// served calls on a document tier match beside its own, so that a Run
/// compiles them as its crawl starts, not on a page (ADRs 0138 and 0140).
pub fn compile_selectors(work: &CountedWork) {
    for selector in SELECTORS {
        let _ = work.literal_selector(Row::PageSelectorCompilations, selector);
    }
}

/// Whether `document` holds a stylesheet: a `<style>` element, or a
/// `<link>` whose `rel` names `stylesheet`, an alternate one included.
fn styled(document: &ParsedHtml, work: &CountedWork) -> bool {
    !document
        .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "style"))
        .is_empty()
        || document
            .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "link[rel]"))
            .nodes()
            .iter()
            .any(|link| {
                link.attr("rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|kind| kind.eq_ignore_ascii_case("stylesheet"))
                })
            })
}

/// The value of the property `property` in `node`'s inline `style`, lower
/// cased and without `!important`; the last declaration wins, as in CSS.
pub(crate) fn style(node: &NodeRef<'_>, property: &str) -> Option<String> {
    let style = no_ns_attr(node, "style")?;
    style
        .split(';')
        .filter_map(|declaration| declaration.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case(property))
        .map(|(_, value)| {
            value
                .trim()
                .to_ascii_lowercase()
                .trim_end_matches("!important")
                .trim()
                .to_owned()
        })
        .next_back()
}

/// What the markup of `document` says of the single matched `element` for a
/// strict state wait (`wait_for`), returning `None` when stylesheets, layout,
/// or a closed `<details>` make visibility uncertain.
pub(crate) fn shown_element(
    document: &ParsedHtml,
    element: NodeRef<'_>,
    work: &CountedWork,
) -> Option<Shown> {
    if is_markup_hidden(&element) {
        return Some(Shown::Hidden);
    }
    let chain: Vec<NodeRef<'_>> = std::iter::once(element)
        .chain(element.ancestors_it(None))
        .filter(NodeRef::is_element)
        .collect();
    if chain
        .iter()
        .enumerate()
        .any(|(idx, node)| !(is_html_element(node) || (idx == 0 && is_svg_tag(node, "svg"))))
    {
        return None;
    }
    let in_closed_details = chain
        .iter()
        .skip(1)
        .any(|node| is_html_tag(node, "details") && !has_no_ns_attr(node, "open"));
    (draws(&element) && !in_closed_details && !styled(document, work)).then_some(Shown::Visible)
}

/// Answers a non-waiting question (`is_visible` / `is_hidden` / `filter({ visible })`)
/// directly from static markup without escalating on stylesheets.
pub(crate) fn visible_in_markup(element: &NodeRef<'_>) -> bool {
    if is_markup_hidden(element) {
        return false;
    }
    let chain: Vec<NodeRef<'_>> = std::iter::once(*element)
        .chain(element.ancestors_it(None))
        .filter(NodeRef::is_element)
        .collect();
    for (idx, ancestor) in chain.iter().enumerate().skip(1) {
        if is_html_tag(ancestor, "details") && !has_no_ns_attr(ancestor, "open") {
            let first_summary = ancestor
                .children_it(false)
                .find(|child| child.is_element() && is_html_tag(child, "summary"));
            let in_summary = first_summary.is_some_and(|summary| chain[idx - 1].id == summary.id);
            if !in_summary {
                return false;
            }
        }
    }
    draws(element)
}

/// Whether `tag` is one of [`HIDING`], which hides itself and all it holds.
pub(crate) fn is_hiding_tag(tag: &str) -> bool {
    HIDING.contains(&tag)
}

/// Whether a single resolved `element` (after following `<label>` to its
/// control) is enabled according to static markup rules; `None` when static
/// markup cannot decide (e.g. custom elements or CSS `user-modify`).
pub(crate) fn enabled_element(
    document: &ParsedHtml,
    html: &str,
    element: NodeRef<'_>,
) -> Option<bool> {
    let control = retarget_label(document, html, element)?;
    is_disabled(control).map(|disabled| !disabled)
}

fn is_markup_hidden(element: &NodeRef<'_>) -> bool {
    let chain: Vec<NodeRef<'_>> = std::iter::once(*element)
        .chain(element.ancestors_it(None))
        .filter(NodeRef::is_element)
        .collect();
    let hidden_input = is_html_tag(element, "input")
        && with_no_ns_attr(element, "type", |kind| kind.eq_ignore_ascii_case("hidden"))
            .unwrap_or(false);
    hidden_input
        || chain.iter().any(|node| {
            (is_html_element(node)
                && (has_no_ns_attr(node, "hidden")
                    || with_local_name(node, false, |name| HIDING.contains(&name))))
                || style(node, "display").as_deref() == Some("none")
        })
        || chain
            .iter()
            .find_map(|node| style(node, "visibility"))
            .is_some_and(|visibility| visibility == "hidden" || visibility == "collapse")
}

fn draws(element: &NodeRef<'_>) -> bool {
    !element.text().trim().is_empty()
        || std::iter::once(*element)
            .chain(element.descendants())
            .any(|node| is_drawn_element(&node))
}

#[cfg(test)]
mod tests;
