//! Pure HTML/XML attribute escaping, scheme classification, `srcset` splitting,
//! and meta-refresh / XML processing-instruction attribute extraction for
//! static HTML folder sanitization (#4867).

use std::borrow::Cow;

use goodfetch_extractor::decode_attribute_value;
use lol_html::html_content::ContentType;
use lol_html::send::Element;

/// Reads attribute `name` from `el` and decodes WHATWG HTML character
/// references (`lol_html` returns raw attribute text without decoding).
pub(super) fn decoded_attr(el: &Element<'_, '_>, name: &str) -> Option<String> {
    el.get_attribute(name)
        .map(|raw| decode_attribute_value(&raw).into_owned())
}

/// Escapes `&`, `<`, and `>` before `lol_html::Element::set_attribute` (which
/// only escapes `"` via `escape_double_quotes_only`).
pub(super) fn escape_attr_for_lol_html(value: &str) -> Cow<'_, str> {
    if !value.contains(['&', '<', '>']) {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    Cow::Owned(out)
}

/// Sets attribute `name` on `el` with `&`/`<`/`>` escaped (`lol_html` escapes `"`).
pub(super) fn set_escaped_attr(el: &mut Element<'_, '_>, name: &str, value: &str) {
    let escaped = escape_attr_for_lol_html(value);
    let _ = el.set_attribute(name, &escaped);
}

/// Extracts the quoted `href` pseudo-attribute from an XML processing
/// instruction body (such as `xml-stylesheet type="text/css" href="..."`).
pub(super) fn extract_pi_href(pi_body: &str) -> Option<String> {
    let lower = pi_body.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("href") {
        let start = search_from + rel;
        let boundary_ok = start == 0 || pi_body.as_bytes()[start - 1].is_ascii_whitespace();
        let after_name = pi_body[start + 4..].trim_start();
        if boundary_ok && let Some(after_eq) = after_name.strip_prefix('=') {
            let val = after_eq.trim_start();
            let quote = val.bytes().next()?;
            if quote == b'"' || quote == b'\'' {
                let rest = &val[1..];
                let end = rest.find(char::from(quote))?;
                return Some(rest[..end].to_owned());
            }
        }
        search_from = start + 4;
    }
    None
}

/// Splits the next `(candidate, remainder)` from a `srcset` / `imagesrcset`
/// attribute value, respecting commas inside `data:` URIs.
pub(super) fn split_next_srcset_candidate(input: &str) -> (&str, &str) {
    let bytes = input.as_bytes();
    let mut i = 0;
    let is_data = input.len() >= 5 && input[..5].eq_ignore_ascii_case("data:");
    if is_data {
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    while i < bytes.len() {
        if bytes[i] == b',' {
            return (&input[..i], input[i + 1..].trim_start());
        }
        i += 1;
    }
    (input, "")
}

/// Inserts a visible, network-inert missing-resource badge after `el`.
pub(super) fn append_missing_badge(el: &mut Element<'_, '_>, url: &str) {
    let escaped = escape_html(url);
    el.after(
        &format!(
            "<span class=\"goodfetch-missing-badge\" data-goodfetch-missing=\"{escaped}\">[missing: {escaped}]</span>"
        ),
        ContentType::Html,
    );
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Extracts the target URL from a `<meta http-equiv="refresh" content="...">` value.
pub(super) fn extract_meta_refresh_url(content: &str) -> Option<String> {
    let lower = content.to_ascii_lowercase();
    let idx = lower.find("url=")?;
    let raw = content[idx + 4..].trim();
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(raw)
        .trim();
    (!unquoted.is_empty()).then(|| unquoted.to_owned())
}

/// Returns the ASCII-lowercased URL scheme after stripping control/whitespace
/// characters (matching browser URL parsing for scheme smuggling defense).
pub(super) fn normalized_scheme(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect();
    let colon = cleaned.find(':')?;
    let scheme = &cleaned[..colon];
    if !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        Some(scheme.to_ascii_lowercase())
    } else {
        None
    }
}

/// Whether `scheme`/`raw` is an active or unsafe URI (`javascript:`,
/// `vbscript:`, or a `data:` URI outside the static image/font/media allowlist).
pub(super) fn is_dangerous_scheme(scheme: &str, raw: &str) -> bool {
    if matches!(scheme, "javascript" | "vbscript") {
        return true;
    }
    if scheme == "data" {
        let cleaned: String = raw.chars().filter(|c| !c.is_ascii_control()).collect();
        let after_colon = cleaned
            .split_once(':')
            .map_or("", |(_, rest)| rest.trim_start());
        let header = after_colon
            .split_once(',')
            .map_or(after_colon, |(meta, _)| meta)
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if header.is_empty() {
            return false; // `data:,` empty inert URI
        }
        let safe = matches!(
            header.as_str(),
            "image/png"
                | "image/jpeg"
                | "image/jpg"
                | "image/gif"
                | "image/webp"
                | "image/x-icon"
                | "image/vnd.microsoft.icon"
                | "font/woff2"
                | "font/woff"
                | "font/ttf"
                | "font/otf"
                | "application/font-woff"
                | "application/font-woff2"
        ) || header.starts_with("audio/")
            || header.starts_with("video/");
        return !safe;
    }
    false
}
