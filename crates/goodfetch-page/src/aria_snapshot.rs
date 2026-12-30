//! Pure accessibility snapshot script composition, typed CDP tree decoding,
//! raw-first Secret masking, and Playwright-compatible YAML 1.2 rendering
//! (ADRs 0091 and 0121, #2464).
//!
//! One canonical DOM walk (`aria_snapshot/snapshot.js`) serves both
//! `page.aria_snapshot` and `locator.aria_snapshot`, running synchronously in
//! the guard's isolated world in one engine read with zero scrolling and no
//! Element references in default mode. The script returns raw un-normalized
//! node strings so Rust masks Secrets through [`Masks`] (`Scope::Returned`)
//! *before* whitespace normalization, truncation, and YAML escaping — closing
//! single-quote doubling, whitespace-normalization, and `%placeholder%`
//! unquoted-scalar YAML 1.2 hazards by construction.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::LazyLock;

use goodfetch_engine::mask::{Masks, Scope};
use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::locator::LocatorRef;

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

/// Maximum character length of an accessible name emitted inline in a YAML key,
/// matching Playwright's `renderAriaTree`.
const MAX_INLINE_NAME_CHARS: usize = 900;

/// Maximum character length of a `data:` URL emitted in `/url:` before
/// appending `...`.
const MAX_DATA_URL_CHARS: usize = 256;

/// Maximum Unicode scalar values kept from an ambiguous element's text in a
/// `target_not_unique` error description (applied *after* Secret masking).
const MAX_AMBIGUOUS_TEXT_CHARS: usize = 40;

/// `Runtime.callFunctionOn` declaration for `locator.aria_snapshot`, installing
/// the per-world singleton `SHADOW_OBSERVER_JS` and wrapping the canonical
/// `resolveLocator` helper so composed locators, `getBy*`, XPath, and
/// open/closed shadow roots resolve identically to every other locator call
/// even before `GUARD_BUNDLE` is installed.
pub(crate) fn locator_script() -> &'static str {
    static WRAPPED: LazyLock<String> = LazyLock::new(|| {
        format!(
            "function(arg) {{ ({})(); return ({RAW_SCRIPT})(arg, {}); }}",
            crate::locator::SHADOW_OBSERVER_JS,
            crate::locator::RESOLVE_JS,
        )
    });
    WRAPPED.as_str()
}

/// Options encoded into [`PAGE_SCRIPT`]'s single JSON argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PageArgument {
    /// Whether to collect each element's rounded viewport bounding box.
    pub(crate) boxes: bool,
}

/// Builds the JSON argument for [`PAGE_SCRIPT`].
#[must_use]
pub(crate) const fn page_argument(boxes: bool) -> PageArgument {
    PageArgument { boxes }
}

/// Builds the JSON argument for [`locator_script`].
#[must_use]
pub(crate) fn locator_argument(
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    boxes: bool,
) -> Value {
    let mut arg = json!({
        "locator": {
            "selector": locator.selector,
            "by": locator.by,
            "steps": locator.steps,
        },
        "test_id_attribute": test_id_attribute,
        "boxes": boxes,
    });
    if crate::locator::is_pure_xpath(locator)
        && let Some(map) = arg.as_object_mut()
    {
        map.insert("preserve_mutated".to_owned(), Value::Bool(true));
    }
    arg
}

/// Tri-state ARIA attribute (`checked` or `pressed`) decoded from `snapshot.js`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TriState {
    True,
    Mixed,
}

impl<'de> Deserialize<'de> for TriState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TriStateVisitor;

        impl Visitor<'_> for TriStateVisitor {
            type Value = TriState;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("true or \"mixed\"")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                if value {
                    Ok(TriState::True)
                } else {
                    Err(E::custom("expected true or \"mixed\", got false"))
                }
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "mixed" => Ok(TriState::Mixed),
                    other => Err(E::unknown_variant(other, &["mixed"])),
                }
            }
        }

        deserializer.deserialize_any(TriStateVisitor)
    }
}

/// ARIA `invalid` state decoded from `snapshot.js`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InvalidState {
    True,
    Grammar,
    Spelling,
}

impl<'de> Deserialize<'de> for InvalidState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InvalidStateVisitor;

        impl Visitor<'_> for InvalidStateVisitor {
            type Value = InvalidState;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("true, \"grammar\", or \"spelling\"")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                if value {
                    Ok(InvalidState::True)
                } else {
                    Err(E::custom(
                        "expected true, \"grammar\", or \"spelling\", got false",
                    ))
                }
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "grammar" => Ok(InvalidState::Grammar),
                    "spelling" => Ok(InvalidState::Spelling),
                    other => Err(E::unknown_variant(other, &["grammar", "spelling"])),
                }
            }
        }

        deserializer.deserialize_any(InvalidStateVisitor)
    }
}

/// One child of an [`AriaNode`]: either raw text or a nested ARIA node.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum AriaChild {
    Text(String),
    Node(AriaNode),
}

/// Compact accessibility tree node decoded from `snapshot.js` before masking
/// and YAML rendering.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct AriaNode {
    /// ARIA role (`"fragment"` for the synthetic root container).
    #[serde(rename = "r")]
    pub(crate) role: String,
    /// Raw accessible name (un-normalized).
    #[serde(rename = "n", default)]
    pub(crate) name: String,
    /// Child text fragments and nested ARIA nodes.
    #[serde(rename = "c", default)]
    pub(crate) children: Vec<AriaChild>,
    /// Raw `href` attribute for `link` nodes.
    #[serde(rename = "url", default)]
    pub(crate) url: Option<String>,
    /// Raw `placeholder` attribute for `textbox` nodes.
    #[serde(rename = "ph", default)]
    pub(crate) placeholder: Option<String>,
    /// `checked` state when active (`true` or `"mixed"`).
    #[serde(rename = "ch", default)]
    pub(crate) checked: Option<TriState>,
    /// `disabled` state when `true`.
    #[serde(rename = "d", default)]
    pub(crate) disabled: bool,
    /// `expanded` state when `true`.
    #[serde(rename = "e", default)]
    pub(crate) expanded: bool,
    /// `invalid` state when active (`true`, `"grammar"`, or `"spelling"`).
    #[serde(rename = "i", default)]
    pub(crate) invalid: Option<InvalidState>,
    /// Heading / listitem / row / treeitem level when non-zero.
    #[serde(rename = "l", default)]
    pub(crate) level: u32,
    /// `pressed` state when active (`true` or `"mixed"`).
    #[serde(rename = "pr", default)]
    pub(crate) pressed: Option<TriState>,
    /// `selected` state when `true`.
    #[serde(rename = "s", default)]
    pub(crate) selected: bool,
    /// Rounded viewport bounding box `[x, y, width, height]` when `boxes: true`.
    #[serde(rename = "b", default)]
    pub(crate) bounds: Option<[i64; 4]>,
}

/// One ambiguous element observation returned by `locator_script` before Rust
/// masks Secrets and truncates its text snippet.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct AmbiguousMatch {
    /// Opening HTML tag with `id` and first 3 classes.
    pub(crate) label: String,
    /// Full raw `textContent`, masked in Rust before truncation.
    pub(crate) text: String,
}

/// Decoded answer of [`PAGE_SCRIPT`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PageAnswer {
    /// Accessibility tree captured successfully.
    Ok {
        tree: AriaNode,
        #[serde(default)]
        dom_mutated: bool,
    },
}

/// Wire reply of [`locator_script`], pairing [`LocatorAnswer`] with whether
/// the guard world's shadow-aware `MutationObserver` flagged a DOM mutation.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct LocatorReply {
    #[serde(flatten)]
    pub(crate) answer: LocatorAnswer,
    #[serde(default)]
    pub(crate) dom_mutated: bool,
}

/// Decoded answer of [`locator_script`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum LocatorAnswer {
    /// Unique element matched and snapshotted.
    Ok { tree: AriaNode },
    /// No element matched the locator yet.
    Missing,
    /// More than one element matched the locator.
    Ambiguous { matches: Vec<AmbiguousMatch> },
    /// Selector or XPath expression failed to parse in the DOM.
    Invalid {
        selector: Option<String>,
        message: String,
    },
}

/// Renders a raw accessibility tree into Playwright-compatible YAML 1.2 after
/// masking Secrets (`Scope::Returned`) on the raw strings and normalizing
/// whitespace.
#[must_use]
pub(crate) fn render(fragment: &AriaNode, masks: &Masks, max_depth: Option<u32>) -> String {
    let mut lines: Vec<String> = Vec::new();
    for child in &fragment.children {
        match child {
            AriaChild::Text(raw) => {
                let text = mask_and_normalize(raw, masks);
                if !text.is_empty() {
                    push_text_line(&mut lines, &text, 0);
                }
            }
            AriaChild::Node(node) => {
                visit_node(node, masks, max_depth, 0, &mut lines);
            }
        }
    }
    lines.join("\n")
}

/// Masks and formats ambiguous locator match descriptions for
/// `target_not_unique` errors without splitting Secrets or UTF-8 characters.
#[must_use]
pub(crate) fn format_ambiguous_matches(matches: Vec<AmbiguousMatch>, masks: &Masks) -> Vec<String> {
    matches
        .into_iter()
        .map(|entry| {
            let label = masks.apply(&entry.label, Scope::Returned);
            let text = mask_and_normalize(&entry.text, masks);
            if text.is_empty() {
                match label {
                    Cow::Borrowed(_) => entry.label,
                    Cow::Owned(masked) => masked,
                }
            } else {
                let mut out = String::with_capacity(
                    label.len() + text.len().min(MAX_AMBIGUOUS_TEXT_CHARS * 4),
                );
                out.push_str(&label);
                for ch in text.chars().take(MAX_AMBIGUOUS_TEXT_CHARS) {
                    out.push(ch);
                }
                out
            }
        })
        .collect()
}

/// One normalized child ready for YAML rendering.
enum CleanChild<'a> {
    Text(Cow<'a, str>),
    Node(&'a AriaNode),
}

fn visit_node(
    node: &AriaNode,
    masks: &Masks,
    max_depth: Option<u32>,
    depth: u32,
    lines: &mut Vec<String>,
) {
    let name = mask_and_normalize(&node.name, masks);
    let mut children: Vec<CleanChild<'_>> = Vec::with_capacity(node.children.len());
    for child in &node.children {
        match child {
            AriaChild::Text(raw) => {
                let text = mask_and_normalize(raw, masks);
                if !text.is_empty() {
                    children.push(CleanChild::Text(text));
                }
            }
            AriaChild::Node(child_node) => {
                children.push(CleanChild::Node(child_node));
            }
        }
    }
    if node.role != "textbox"
        && children.len() == 1
        && matches!(&children[0], CleanChild::Text(text) if text.as_ref() == name.as_ref())
    {
        children.clear();
    }

    let at_depth_limit = max_depth.is_some_and(|limit| depth >= limit);
    let mut props: Vec<(&'static str, Cow<'_, str>)> = Vec::new();
    if !at_depth_limit {
        if let Some(raw_url) = &node.url {
            let masked = masks.apply(raw_url, Scope::Returned);
            props.push(("url", truncate_data_url(masked)));
        }
        if let Some(raw_placeholder) = &node.placeholder {
            let placeholder = mask_and_normalize(raw_placeholder, masks);
            if placeholder.as_ref() != name.as_ref() {
                props.push(("placeholder", placeholder));
            }
        }
    }

    let single_text_child = match children.as_slice() {
        [CleanChild::Text(text)] => Some(text.as_ref()),
        _ => None,
    };

    let key = create_key(node, &name);
    let mut line = String::with_capacity(usize::try_from(depth).unwrap_or(0) * 2 + 2 + key.len());
    push_indent(&mut line, depth);
    line.push_str("- ");
    push_yaml_key(&mut line, &key);

    if single_text_child.is_none() && props.is_empty() && (at_depth_limit || children.is_empty()) {
        lines.push(line);
    } else if let Some(text) = single_text_child
        && props.is_empty()
    {
        line.push_str(": ");
        push_yaml_value(&mut line, text);
        lines.push(line);
    } else {
        line.push(':');
        lines.push(line);
        for (prop_name, prop_val) in props {
            let mut prop_line = String::new();
            push_indent(&mut prop_line, depth + 1);
            prop_line.push_str("- /");
            prop_line.push_str(prop_name);
            prop_line.push_str(": ");
            push_yaml_value(&mut prop_line, &prop_val);
            lines.push(prop_line);
        }
        if let Some(text) = single_text_child {
            push_text_line(lines, text, depth + 1);
        } else {
            for child in children {
                match child {
                    CleanChild::Text(text) => push_text_line(lines, &text, depth + 1),
                    CleanChild::Node(child_node) => {
                        visit_node(child_node, masks, max_depth, depth + 1, lines);
                    }
                }
            }
        }
    }
}

fn push_indent(out: &mut String, depth: u32) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn push_text_line(lines: &mut Vec<String>, text: &str, depth: u32) {
    if text.is_empty() {
        return;
    }
    let mut line = String::new();
    push_indent(&mut line, depth);
    line.push_str("- text: ");
    push_yaml_value(&mut line, text);
    lines.push(line);
}

fn create_key(node: &AriaNode, name: &str) -> String {
    let mut key = String::with_capacity(node.role.len() + name.len() + 16);
    key.push_str(&node.role);
    if !name.is_empty() && name.chars().count() <= MAX_INLINE_NAME_CHARS {
        key.push(' ');
        let quoted = serde_json::to_string(name).expect("invariant: a string serializes to JSON");
        key.push_str(&quoted);
    }
    match node.checked {
        Some(TriState::Mixed) => key.push_str(" [checked=mixed]"),
        Some(TriState::True) => key.push_str(" [checked]"),
        None => {}
    }
    if node.disabled {
        key.push_str(" [disabled]");
    }
    if node.expanded {
        key.push_str(" [expanded]");
    }
    match node.invalid {
        Some(InvalidState::Grammar) => key.push_str(" [invalid=grammar]"),
        Some(InvalidState::Spelling) => key.push_str(" [invalid=spelling]"),
        Some(InvalidState::True) => key.push_str(" [invalid]"),
        None => {}
    }
    if node.level > 0 {
        let _ = write!(key, " [level={}]", node.level);
    }
    match node.pressed {
        Some(TriState::Mixed) => key.push_str(" [pressed=mixed]"),
        Some(TriState::True) => key.push_str(" [pressed]"),
        None => {}
    }
    if node.selected {
        key.push_str(" [selected]");
    }
    if let Some([x, y, width, height]) = node.bounds {
        let _ = write!(key, " [box={x},{y},{width},{height}]");
    }
    key
}

/// Masks `raw` through `masks` (`Scope::Returned`) before normalizing
/// whitespace, then re-masks only if normalization altered the string (catching
/// single-space Secrets split across HTML newlines/indentation), borrowing
/// without allocation when neither step changes the input.
fn mask_and_normalize<'a>(raw: &'a str, masks: &Masks) -> Cow<'a, str> {
    match masks.apply(raw, Scope::Returned) {
        Cow::Borrowed(text) => match normalize_white_space(text) {
            Cow::Borrowed(clean) => Cow::Borrowed(clean),
            Cow::Owned(clean) => match masks.apply(&clean, Scope::Returned) {
                Cow::Borrowed(_) => Cow::Owned(clean),
                Cow::Owned(masked_clean) => Cow::Owned(masked_clean),
            },
        },
        Cow::Owned(masked) => match normalize_white_space(&masked) {
            Cow::Borrowed(_) => Cow::Owned(masked),
            Cow::Owned(clean) => match masks.apply(&clean, Scope::Returned) {
                Cow::Borrowed(_) => Cow::Owned(clean),
                Cow::Owned(masked_clean) => Cow::Owned(masked_clean),
            },
        },
    }
}

/// Matches JS's `/\s/` character class (`White_Space` plus U+FEFF BOM).
const fn is_js_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

/// Strips U+200B zero-width spaces, collapses whitespace runs to a single ASCII
/// space, and trims leading/trailing whitespace, borrowing when already clean.
fn normalize_white_space(text: &str) -> Cow<'_, str> {
    let mut prev_space = false;
    let mut already_clean = true;
    for (idx, ch) in text.char_indices() {
        if ch == '\u{200b}' {
            already_clean = false;
            break;
        }
        if is_js_whitespace(ch) {
            if ch != ' ' || idx == 0 || prev_space {
                already_clean = false;
                break;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
    }
    if already_clean && !prev_space {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch == '\u{200b}' {
            continue;
        }
        if is_js_whitespace(ch) {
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
    Cow::Owned(out)
}

fn truncate_data_url(url: Cow<'_, str>) -> Cow<'_, str> {
    if url.starts_with("data:") && url.chars().count() > MAX_DATA_URL_CHARS {
        let mut truncated: String = url.chars().take(MAX_DATA_URL_CHARS).collect();
        truncated.push_str("...");
        Cow::Owned(truncated)
    } else {
        url
    }
}

const fn is_yaml_control_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0000}'..='\u{0008}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
    )
}

fn is_yaml_keyword(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "y" | "n" | "yes" | "no" | "true" | "false" | "on" | "off" | "null" | "~"
    )
}

fn is_yaml_number(s: &str) -> bool {
    if s.parse::<f64>().is_ok_and(|value| !value.is_nan()) {
        return true;
    }
    if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if let Some(rest) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        return !rest.is_empty() && rest.bytes().all(|byte| matches!(byte, b'0'..=b'7'));
    }
    if let Some(rest) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        return !rest.is_empty() && rest.bytes().all(|byte| matches!(byte, b'0' | b'1'));
    }
    false
}

/// Whether `s` requires quoting to be a valid YAML 1.2 scalar (including leading
/// `%` directive indicators such as masked `%placeholder%` tokens).
fn yaml_string_needs_quotes(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.chars().next().is_some_and(is_js_whitespace)
        || s.chars().last().is_some_and(is_js_whitespace)
    {
        return true;
    }
    if s.chars().any(is_yaml_control_char) {
        return true;
    }
    if matches!(
        s.as_bytes()[0],
        b'-' | b'['
            | b'&'
            | b'*'
            | b']'
            | b','
            | b'?'
            | b'!'
            | b'>'
            | b'|'
            | b'@'
            | b'"'
            | b'\''
            | b'#'
            | b'%'
    ) {
        return true;
    }
    if s.contains(['{', '}', '`', '\n', '\r']) {
        return true;
    }
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == ':' && chars.peek().is_none_or(|&next| is_js_whitespace(next)) {
            return true;
        }
        if is_js_whitespace(ch) && chars.peek() == Some(&'#') {
            return true;
        }
    }
    is_yaml_keyword(s) || is_yaml_number(s)
}

fn push_yaml_key(out: &mut String, s: &str) {
    if !yaml_string_needs_quotes(s) {
        out.push_str(s);
        return;
    }
    if s.chars().any(is_yaml_control_char) {
        push_yaml_value(out, s);
        return;
    }
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
}

fn push_yaml_value(out: &mut String, s: &str) {
    if !yaml_string_needs_quotes(s) {
        out.push_str(s);
        return;
    }
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}' => {
                let _ = write!(out, "\\x{:02x}", u32::from(ch));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::mask::{Reach, Redaction};
    use secrecy::SecretString;

    use super::*;

    fn masks_with(entries: &[(&str, &str)]) -> (Masks, goodfetch_engine::mask::Mask) {
        let masks = Masks::new();
        let run_mask = masks.for_run(Redaction::On);
        for &(name, value) in entries {
            run_mask.join(name, &SecretString::from(value.to_owned()), Reach::Value);
        }
        (masks, run_mask)
    }

    #[test]
    fn page_argument_serializes_boxes() {
        let arg = serde_json::to_value(page_argument(true)).unwrap();
        assert_eq!(arg, json!({ "boxes": true }));

        let default_arg = serde_json::to_value(page_argument(false)).unwrap();
        assert_eq!(default_arg, json!({ "boxes": false }));
    }

    #[test]
    fn locator_answer_decodes_all_variants() {
        let ok: LocatorAnswer = serde_json::from_value(json!({
            "status": "ok",
            "tree": { "r": "fragment", "c": [{ "r": "button", "n": "Go" }] }
        }))
        .unwrap();
        assert_eq!(
            ok,
            LocatorAnswer::Ok {
                tree: AriaNode {
                    role: "fragment".to_owned(),
                    children: vec![AriaChild::Node(AriaNode {
                        role: "button".to_owned(),
                        name: "Go".to_owned(),
                        ..AriaNode::default()
                    })],
                    ..AriaNode::default()
                }
            }
        );

        let missing: LocatorAnswer =
            serde_json::from_value(json!({ "status": "missing" })).unwrap();
        assert_eq!(missing, LocatorAnswer::Missing);

        let ambiguous: LocatorAnswer = serde_json::from_value(json!({
            "status": "ambiguous",
            "matches": [
                { "label": "<button>", "text": "A" },
                { "label": "<button>", "text": "B" }
            ]
        }))
        .unwrap();
        assert_eq!(
            ambiguous,
            LocatorAnswer::Ambiguous {
                matches: vec![
                    AmbiguousMatch {
                        label: "<button>".to_owned(),
                        text: "A".to_owned(),
                    },
                    AmbiguousMatch {
                        label: "<button>".to_owned(),
                        text: "B".to_owned(),
                    },
                ]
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
        assert!(script.contains("goodfetch.guard."));
        assert!(script.contains("shadowObserver"));
        assert!(script.contains("withMut({\n        status: \"invalid\""));
    }

    #[test]
    fn render_masks_single_quoted_key_secrets_without_leak() {
        let (masks, _guard) = masks_with(&[
            ("api_key", "p@ss'w0rd99"),
            ("btn_secret", "my'secret: 12345"),
        ]);
        let tree = AriaNode {
            role: "fragment".to_owned(),
            children: vec![
                AriaChild::Node(AriaNode {
                    role: "heading".to_owned(),
                    name: "API Key: p@ss'w0rd99".to_owned(),
                    level: 1,
                    children: vec![AriaChild::Text(" API Key: p@ss'w0rd99 ".to_owned())],
                    ..AriaNode::default()
                }),
                AriaChild::Node(AriaNode {
                    role: "button".to_owned(),
                    name: "my'secret: 12345".to_owned(),
                    ..AriaNode::default()
                }),
            ],
            ..AriaNode::default()
        };

        let yaml = render(&tree, &masks, None);
        assert_eq!(
            yaml,
            "- 'heading \"API Key: %api_key%\" [level=1]'\n- button \"%btn_secret%\""
        );
        assert!(!yaml.contains("p@ss"));
        assert!(!yaml.contains("w0rd99"));
        assert!(!yaml.contains("my'secret"));
        assert!(!yaml.contains("12345"));
    }

    #[test]
    fn render_masks_whitespace_and_zwsp_secrets_and_quotes_placeholder_scalars() {
        let (masks, _guard) = masks_with(&[
            ("pem_secret", "line1-secret\nline2-token"),
            ("tab_secret", "  lead\t\u{00a0}mid  \u{200b}tail  "),
            ("plain_token", "plain_secret_value"),
        ]);
        let tree = AriaNode {
            role: "fragment".to_owned(),
            children: vec![
                AriaChild::Node(AriaNode {
                    role: "textbox".to_owned(),
                    name: "PEM".to_owned(),
                    children: vec![AriaChild::Text("line1-secret\nline2-token".to_owned())],
                    ..AriaNode::default()
                }),
                AriaChild::Node(AriaNode {
                    role: "textbox".to_owned(),
                    name: "Tabby".to_owned(),
                    children: vec![AriaChild::Text(
                        "  lead\t\u{00a0}mid  \u{200b}tail  ".to_owned(),
                    )],
                    ..AriaNode::default()
                }),
                AriaChild::Node(AriaNode {
                    role: "textbox".to_owned(),
                    name: "API Token".to_owned(),
                    children: vec![AriaChild::Text("plain_secret_value".to_owned())],
                    ..AriaNode::default()
                }),
                AriaChild::Text("plain_secret_value".to_owned()),
            ],
            ..AriaNode::default()
        };

        let yaml = render(&tree, &masks, None);
        assert_eq!(
            yaml,
            concat!(
                "- textbox \"PEM\": \"%pem_secret%\"\n",
                "- textbox \"Tabby\": \"%tab_secret%\"\n",
                "- textbox \"API Token\": \"%plain_token%\"\n",
                "- text: \"%plain_token%\""
            )
        );
        assert!(!yaml.contains("line1-secret"));
        assert!(!yaml.contains("lead"));
        assert!(!yaml.contains("plain_secret_value"));
    }

    #[test]
    fn render_depth_zero_emits_no_depth_one_lines() {
        let masks = Masks::new();
        let tree = AriaNode {
            role: "fragment".to_owned(),
            children: vec![
                AriaChild::Node(AriaNode {
                    role: "link".to_owned(),
                    name: "Manual".to_owned(),
                    url: Some("https://example.test/manual".to_owned()),
                    ..AriaNode::default()
                }),
                AriaChild::Node(AriaNode {
                    role: "textbox".to_owned(),
                    name: "Email".to_owned(),
                    placeholder: Some("you@example.test".to_owned()),
                    children: vec![AriaChild::Text("alice@example.test".to_owned())],
                    ..AriaNode::default()
                }),
                AriaChild::Node(AriaNode {
                    role: "region".to_owned(),
                    name: "Card".to_owned(),
                    children: vec![AriaChild::Node(AriaNode {
                        role: "heading".to_owned(),
                        name: "Kettle".to_owned(),
                        level: 2,
                        ..AriaNode::default()
                    })],
                    ..AriaNode::default()
                }),
            ],
            ..AriaNode::default()
        };

        let yaml = render(&tree, &masks, Some(0));
        assert_eq!(
            yaml,
            concat!(
                "- link \"Manual\"\n",
                "- textbox \"Email\": alice@example.test\n",
                "- region \"Card\""
            )
        );
        for line in yaml.lines() {
            assert!(
                !line.starts_with("  "),
                "depth: 0 must not emit depth-1 lines: {yaml}"
            );
            assert!(
                !line.contains("- /url:")
                    && !line.contains("- /placeholder:")
                    && !line.contains("- text:"),
                "depth: 0 must not emit property or child text lines: {yaml}"
            );
        }
    }

    #[test]
    fn format_ambiguous_matches_masks_before_truncation_and_preserves_utf8() {
        let (masks, _guard) = masks_with(&[("site_token", "straddling-aaaaaaaaaa")]);
        let prefix = "01234567890123456789012345678901234"; // 35 ASCII chars
        let emoji_prefix = "012345678901234567890123456789012345678😀tail";
        let formatted = format_ambiguous_matches(
            vec![
                AmbiguousMatch {
                    label: "<button class=\"dup\">".to_owned(),
                    text: format!("{prefix}straddling-aaaaaaaaaa"),
                },
                AmbiguousMatch {
                    label: "<button class=\"dup\">".to_owned(),
                    text: emoji_prefix.to_owned(),
                },
            ],
            &masks,
        );
        assert!(
            !formatted[0].contains("strad"),
            "must not leak unmaskable secret prefix: {}",
            formatted[0]
        );
        assert!(
            formatted[0].starts_with(&format!("<button class=\"dup\">{prefix}%site")),
            "expected masked prefix before 40-char cut: {}",
            formatted[0]
        );
        assert!(
            formatted[1].ends_with('😀'),
            "expected 40th char emoji intact without splitting surrogate pair: {}",
            formatted[1]
        );
    }
}
