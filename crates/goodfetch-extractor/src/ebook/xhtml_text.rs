//! Text normalization, XML entity decoding, attribute helpers, and link
//! sanitization shared by EPUB XHTML and OPF parsers (spec #4755, #4859).

use std::borrow::Cow;

use quick_xml::XmlVersion;
use quick_xml::events::BytesStart;

use super::path::is_dangerous_uri_scheme;

pub(super) fn local_tag_name(raw: &[u8]) -> String {
    let slice = raw
        .iter()
        .rposition(|&b| b == b':')
        .map_or(raw, |pos| &raw[pos + 1..]);
    String::from_utf8_lossy(slice).to_ascii_lowercase()
}

pub(super) fn attr_value(start: &BytesStart<'_>, name: &str) -> Option<String> {
    for attr in start.attributes().flatten() {
        if local_tag_name(attr.key.as_ref()) == name {
            let raw = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map_or_else(
                    || String::from_utf8_lossy(attr.value.as_ref()).into_owned(),
                    Cow::into_owned,
                );
            return Some(decode_xml_entities(&raw));
        }
    }
    None
}

pub(super) fn extract_code_lang(start: &BytesStart<'_>) -> Option<String> {
    let class = attr_value(start, "class")?;
    for token in class.split_ascii_whitespace() {
        let candidate = token
            .strip_prefix("language-")
            .or_else(|| token.strip_prefix("lang-"));
        if let Some(lang) = candidate
            && !lang.is_empty()
            && lang
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'#'))
        {
            return Some(lang.to_ascii_lowercase());
        }
    }
    None
}

pub(super) fn sanitize_chapter_href(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_dangerous_uri_scheme(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || trimmed.starts_with('#')
    {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

pub(super) fn escape_md_destination(href: &str) -> String {
    href.replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
}

pub(super) fn collapse_inline_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

pub(super) fn normalize_line_endings(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn normalize_block_output(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut consecutive_newlines = 0_usize;
    for ch in trimmed.chars() {
        if ch == '\n' {
            consecutive_newlines += 1;
            if consecutive_newlines <= 2 {
                out.push('\n');
            }
        } else {
            consecutive_newlines = 0;
            out.push(ch);
        }
    }
    out
}

pub(super) fn min_backtick_fence_len(content: &str) -> usize {
    let mut max_run = 0_usize;
    let mut current = 0_usize;
    for b in content.bytes() {
        if b == b'`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    max_run.saturating_add(1).max(3)
}

pub(super) fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some(rel_semi) = bytes[i + 1..].iter().position(|&b| b == b';')
            && rel_semi <= 16
        {
            let entity = &input[i + 1..i + 1 + rel_semi];
            if let Some(resolved) = resolve_named_or_char_ref(entity) {
                out.push_str(&resolved);
                i += rel_semi + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(super) fn resolve_named_or_char_ref(name: &str) -> Option<String> {
    match name {
        "amp" => Some("&".to_owned()),
        "lt" => Some("<".to_owned()),
        "gt" => Some(">".to_owned()),
        "quot" => Some("\"".to_owned()),
        "apos" => Some("'".to_owned()),
        "nbsp" => Some("\u{00A0}".to_owned()),
        "mdash" => Some("\u{2014}".to_owned()),
        "ndash" => Some("\u{2013}".to_owned()),
        "hellip" => Some("\u{2026}".to_owned()),
        "copy" => Some("\u{00A9}".to_owned()),
        other if other.starts_with('#') => {
            let body = &other[1..];
            let code = if let Some(hex) = body.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                body.parse::<u32>().ok()?
            };
            if code == 0 {
                return None;
            }
            char::from_u32(code).map(|c| c.to_string())
        }
        _ => None,
    }
}
