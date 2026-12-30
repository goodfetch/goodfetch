//! WAI-ARIA role/state predicates and static DOM text/label helpers for
//! document-tier composed locator resolution (`tiers::locator`).

use dom_query::{NodeData, NodeId, NodeRef};
use goodfetch_counted_work::ParsedHtml;

use super::super::calls::markup;
use super::TextMatcher;

const SKIP_TAGS: [&str; 4] = ["script", "style", "noscript", "template"];
pub(super) const SECTIONING_ANCESTORS: [&str; 5] = ["article", "aside", "main", "nav", "section"];
const LABELABLE_TAGS: [&str; 7] = [
    "button", "input", "meter", "output", "progress", "select", "textarea",
];

const VALID_ROLES: [&str; 82] = [
    "alert",
    "alertdialog",
    "application",
    "article",
    "banner",
    "blockquote",
    "button",
    "caption",
    "cell",
    "checkbox",
    "code",
    "columnheader",
    "combobox",
    "complementary",
    "contentinfo",
    "definition",
    "deletion",
    "dialog",
    "directory",
    "document",
    "emphasis",
    "feed",
    "figure",
    "form",
    "generic",
    "grid",
    "gridcell",
    "group",
    "heading",
    "img",
    "insertion",
    "link",
    "list",
    "listbox",
    "listitem",
    "log",
    "main",
    "marquee",
    "math",
    "meter",
    "menu",
    "menubar",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "navigation",
    "none",
    "note",
    "option",
    "paragraph",
    "presentation",
    "progressbar",
    "radio",
    "radiogroup",
    "region",
    "row",
    "rowgroup",
    "rowheader",
    "scrollbar",
    "search",
    "searchbox",
    "separator",
    "slider",
    "spinbutton",
    "status",
    "strong",
    "subscript",
    "superscript",
    "switch",
    "tab",
    "table",
    "tablist",
    "tabpanel",
    "term",
    "textbox",
    "time",
    "timer",
    "toolbar",
    "tooltip",
    "tree",
    "treegrid",
    "treeitem",
];

pub(super) const NAME_FROM_CONTENT_ROLES: [&str; 22] = [
    "button",
    "caption",
    "cell",
    "checkbox",
    "columnheader",
    "definition",
    "gridcell",
    "heading",
    "link",
    "listitem",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "radio",
    "row",
    "rowheader",
    "switch",
    "tab",
    "term",
    "tooltip",
    "treeitem",
];

pub(super) fn static_implicit_role(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "article" => "article",
        "blockquote" => "blockquote",
        "caption" => "caption",
        "code" => "code",
        "dialog" => "dialog",
        "figure" => "figure",
        "main" => "main",
        "math" => "math",
        "meter" => "meter",
        "option" => "option",
        "search" => "search",
        "strong" => "strong",
        "table" => "table",
        "time" => "time",
        "aside" => "complementary",
        "button" | "summary" => "button",
        "dd" => "definition",
        "del" => "deletion",
        "details" | "fieldset" | "optgroup" | "address" => "group",
        "dfn" | "dt" => "term",
        "em" => "emphasis",
        "hr" => "separator",
        "ins" => "insertion",
        "menu" | "ol" | "ul" => "list",
        "nav" => "navigation",
        "output" => "status",
        "p" => "paragraph",
        "progress" => "progressbar",
        "sub" => "subscript",
        "sup" => "superscript",
        "tbody" | "tfoot" | "thead" => "rowgroup",
        "textarea" => "textbox",
        "tr" => "row",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
        _ => return None,
    })
}

pub(super) fn tag_name(node: &NodeRef<'_>) -> String {
    node.node_name()
        .map(|name| name.to_ascii_lowercase())
        .unwrap_or_default()
}

pub(super) fn input_type(element: &NodeRef<'_>) -> String {
    element
        .attr("type")
        .map_or_else(|| "text".to_owned(), |value| value.to_ascii_lowercase())
}

pub(super) fn is_labelable(element: &NodeRef<'_>) -> bool {
    let tag = tag_name(element);
    if !LABELABLE_TAGS.contains(&tag.as_str()) {
        return false;
    }
    !(tag == "input" && input_type(element).trim() == "hidden")
}

pub(super) fn first_labelable_descendant(label: NodeRef<'_>) -> Option<NodeId> {
    let mut stack: Vec<NodeRef<'_>> = label.children_it(false).collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        if is_labelable(&node) {
            return Some(node.id);
        }
        if tag_name(&node) != "template" {
            let mut children: Vec<NodeRef<'_>> = node.children_it(false).collect();
            children.reverse();
            stack.extend(children);
        }
    }
    None
}

pub(super) fn collect_elements<'a>(
    tree: &'a ParsedHtml,
    scope: Option<NodeRef<'a>>,
) -> Vec<NodeRef<'a>> {
    let root = scope.unwrap_or_else(|| tree.root());
    let mut elements = Vec::new();
    let mut stack: Vec<NodeRef<'a>> = root.children_it(false).collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        elements.push(node);
        if tag_name(&node) != "template" {
            let mut children: Vec<NodeRef<'a>> = node.children_it(false).collect();
            children.reverse();
            stack.extend(children);
        }
    }
    elements
}

pub(super) fn query_by_attr<'a>(
    tree: &'a ParsedHtml,
    scope: Option<NodeRef<'a>>,
    attribute: &str,
    matcher: &TextMatcher,
    raw: bool,
) -> Vec<NodeRef<'a>> {
    collect_elements(tree, scope)
        .into_iter()
        .filter(|element| {
            element.attr(attribute).is_some_and(|value| {
                if raw {
                    matcher.matches_raw(&value)
                } else {
                    matcher.matches(&value)
                }
            })
        })
        .collect()
}

pub(super) fn query_by_text<'a>(
    tree: &'a ParsedHtml,
    scope: Option<NodeRef<'a>>,
    matcher: &TextMatcher,
) -> Vec<NodeRef<'a>> {
    fn walk<'a>(node: NodeRef<'a>, matcher: &TextMatcher, found: &mut Vec<NodeRef<'a>>) -> bool {
        if !node.is_element() {
            return false;
        }
        let tag = tag_name(&node);
        if SKIP_TAGS.contains(&tag.as_str()) {
            return false;
        }
        let mut child_matched = false;
        for child in node.children_it(false) {
            if walk(child, matcher, found) {
                child_matched = true;
            }
        }
        if child_matched {
            return true;
        }
        let text = text_of(node, None);
        if !text.is_empty() && matcher.matches(&text) {
            found.push(node);
            return true;
        }
        false
    }

    let root = scope.unwrap_or_else(|| tree.root());
    let mut found = Vec::new();
    for child in root.children_it(false) {
        walk(child, matcher, &mut found);
    }
    found
}

pub(super) fn normalize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch == '\u{200b}' {
            continue;
        }
        if ch.is_whitespace() || ch == '\u{feff}' {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

enum TextNodeAction {
    Text(String),
    Element(String),
    Skip,
}

fn classify_text_node(node: &NodeRef<'_>) -> TextNodeAction {
    node.query(|inner| match &inner.data {
        NodeData::Text { contents } => TextNodeAction::Text(contents.to_string()),
        NodeData::Element(el) => {
            TextNodeAction::Element(el.name.local.as_ref().to_ascii_lowercase())
        }
        _ => TextNodeAction::Skip,
    })
    .unwrap_or(TextNodeAction::Skip)
}

fn is_input_button(node: &NodeRef<'_>, tag: &str) -> bool {
    tag == "input" && matches!(input_type(node).as_str(), "button" | "submit" | "reset")
}

fn collect_text(node: NodeRef<'_>, out: &mut String, skip_id: Option<NodeId>) {
    if Some(node.id) == skip_id {
        return;
    }
    match classify_text_node(&node) {
        TextNodeAction::Text(text) => out.push_str(&text),
        TextNodeAction::Element(tag) => {
            if SKIP_TAGS.contains(&tag.as_str()) {
                return;
            }
            if is_input_button(&node, &tag) {
                if let Some(value) = node.attr("value") {
                    out.push_str(&value);
                }
                return;
            }
            for child in node.children_it(false) {
                collect_text(child, out, skip_id);
            }
        }
        TextNodeAction::Skip => {}
    }
}

pub(super) fn text_of(element: NodeRef<'_>, skip_id: Option<NodeId>) -> String {
    let mut parts = String::new();
    collect_text(element, &mut parts, skip_id);
    normalize_text(&parts)
}

pub(super) fn collect_accessible_subtree_text(
    node: NodeRef<'_>,
    out: &mut String,
    include_hidden: bool,
    skip_id: Option<NodeId>,
) {
    if Some(node.id) == skip_id {
        return;
    }
    match classify_text_node(&node) {
        TextNodeAction::Text(text) => out.push_str(&text),
        TextNodeAction::Element(tag) => {
            if SKIP_TAGS.contains(&tag.as_str()) {
                return;
            }
            if !include_hidden
                && (node.attr("aria-hidden").as_deref() == Some("true")
                    || node.has_attr("hidden")
                    || is_inline_css_hidden(&node))
            {
                return;
            }
            if let Some(aria_label) = node.attr("aria-label")
                && !aria_label.trim().is_empty()
            {
                out.push(' ');
                out.push_str(&aria_label);
                out.push(' ');
                return;
            }
            if matches!(tag.as_str(), "img" | "area") {
                if let Some(alt) = node.attr("alt")
                    && !alt.is_empty()
                {
                    out.push(' ');
                    out.push_str(&alt);
                    out.push(' ');
                }
                return;
            }
            if is_input_button(&node, &tag) {
                if let Some(value) = node.attr("value") {
                    out.push(' ');
                    out.push_str(&value);
                    out.push(' ');
                }
                return;
            }
            for child in node.children_it(false) {
                collect_accessible_subtree_text(child, out, include_hidden, skip_id);
            }
        }
        TextNodeAction::Skip => {}
    }
}

fn is_inline_css_hidden(node: &NodeRef<'_>) -> bool {
    markup::style(node, "display").as_deref() == Some("none")
        || matches!(
            markup::style(node, "visibility").as_deref(),
            Some("hidden" | "collapse")
        )
}

pub(super) fn is_accessibility_hidden(element: &NodeRef<'_>) -> bool {
    for node in std::iter::once(*element)
        .chain(element.ancestors_it(None))
        .filter(NodeRef::is_element)
    {
        let tag = tag_name(&node);
        if markup::is_hiding_tag(&tag)
            || (tag == "input" && input_type(&node).trim() == "hidden")
            || node.attr("aria-hidden").as_deref() == Some("true")
            || node.has_attr("inert")
            || node.has_attr("hidden")
            || is_inline_css_hidden(&node)
        {
            return true;
        }
    }
    false
}

pub(super) fn explicit_role_of(element: &NodeRef<'_>) -> Option<&'static str> {
    let raw = element.attr("role")?;
    for token in raw.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if let Some(&role) = VALID_ROLES.iter().find(|&&valid| valid == lower) {
            return Some(role);
        }
    }
    None
}

pub(super) fn has_global_aria_or_focusable(element: &NodeRef<'_>) -> bool {
    if element.has_attr("aria-label")
        || element.has_attr("aria-labelledby")
        || element.has_attr("aria-describedby")
    {
        return true;
    }
    if let Some(tabindex) = element
        .attr("tabindex")
        .and_then(|value| value.trim().parse::<i32>().ok())
    {
        return tabindex >= 0;
    }
    let tag = tag_name(element);
    match tag.as_str() {
        "a" | "area" => element.has_attr("href"),
        "button" | "select" | "textarea" => !disabled_state(element),
        "input" => input_type(element).trim() != "hidden" && !disabled_state(element),
        "summary" | "iframe" => true,
        _ => false,
    }
}

pub(super) fn has_ancestor_tag(element: &NodeRef<'_>, tags: &[&str]) -> bool {
    element
        .ancestors_it(None)
        .filter(NodeRef::is_element)
        .any(|ancestor| tags.contains(&tag_name(&ancestor).as_str()))
}

pub(super) fn heading_level(element: &NodeRef<'_>) -> Option<u32> {
    if let Some(aria) = element.attr("aria-level")
        && let Ok(parsed) = aria.trim().parse::<u32>()
        && parsed > 0
    {
        return Some(parsed);
    }
    let tag = tag_name(element);
    let bytes = tag.as_bytes();
    if bytes.len() == 2 && bytes[0] == b'h' && (b'1'..=b'6').contains(&bytes[1]) {
        return Some(u32::from(bytes[1] - b'0'));
    }
    None
}

fn aria_bool(element: &NodeRef<'_>, attr: &str) -> Option<bool> {
    match element.attr(attr).as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

pub(super) fn checked_state(element: &NodeRef<'_>) -> Option<bool> {
    aria_bool(element, "aria-checked").or_else(|| {
        (tag_name(element) == "input"
            && matches!(input_type(element).as_str(), "checkbox" | "radio"))
        .then(|| element.has_attr("checked"))
    })
}

pub(super) fn expanded_state(element: &NodeRef<'_>) -> Option<bool> {
    aria_bool(element, "aria-expanded").or_else(|| {
        (tag_name(element) == "summary")
            .then(|| {
                element
                    .parent()
                    .filter(|parent| parent.is_element() && tag_name(parent) == "details")
                    .map(|details| details.has_attr("open"))
            })
            .flatten()
    })
}

pub(super) fn pressed_state(element: &NodeRef<'_>) -> Option<bool> {
    aria_bool(element, "aria-pressed")
}

pub(super) fn selected_state(element: &NodeRef<'_>) -> Option<bool> {
    aria_bool(element, "aria-selected")
        .or_else(|| (tag_name(element) == "option").then(|| element.has_attr("selected")))
}

pub(super) fn disabled_state(element: &NodeRef<'_>) -> bool {
    if std::iter::once(*element)
        .chain(element.ancestors_it(None))
        .any(|node| node.is_element() && node.attr("aria-disabled").as_deref() == Some("true"))
    {
        return true;
    }
    let tag = tag_name(element);
    let can_disable = matches!(
        tag.as_str(),
        "button" | "input" | "select" | "textarea" | "optgroup" | "option" | "fieldset"
    );
    if can_disable && element.has_attr("disabled") {
        return true;
    }
    if tag == "option"
        && element.parent().is_some_and(|parent| {
            parent.is_element() && tag_name(&parent) == "optgroup" && parent.has_attr("disabled")
        })
    {
        return true;
    }
    if matches!(tag.as_str(), "button" | "input" | "select" | "textarea") {
        let chain: Vec<NodeRef<'_>> = std::iter::once(*element)
            .chain(element.ancestors_it(None))
            .filter(NodeRef::is_element)
            .collect();
        for (idx, ancestor) in chain.iter().enumerate().skip(1) {
            if tag_name(ancestor) == "fieldset" && ancestor.has_attr("disabled") {
                let first_legend = ancestor
                    .children_it(false)
                    .find(|child| child.is_element() && tag_name(child) == "legend");
                let inside_first_legend =
                    first_legend.is_some_and(|legend| chain[idx - 1].id == legend.id);
                if !inside_first_legend {
                    return true;
                }
            }
        }
    }
    false
}
