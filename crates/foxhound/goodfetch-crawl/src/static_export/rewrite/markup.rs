//! Pure shared HTML/XML/CSS helpers for static HTML folder sanitization (#4867):
//! scheme classification, `srcset` splitting, meta-refresh / XML PI / DOCTYPE
//! URL extraction, and HTML `<style>` `<` neutralization.

use std::borrow::Cow;

/// SVG presentation attributes whose value may carry CSS `url(...)` references.
pub(super) const SVG_PRESENTATION_URL_ATTRS: &[&str] = &[
    "fill",
    "stroke",
    "filter",
    "mask",
    "clip-path",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "cursor",
];

/// Returns the XML local name of a lowercased tag or attribute name
/// (`svg:script` -> `script`, `x:href` -> `href`).
pub(super) fn xml_local_name(raw_lower: &str) -> &str {
    raw_lower
        .rsplit_once(':')
        .map_or(raw_lower, |(_, local)| local)
}

/// Whether `local` is an SVG SMIL animation element stripped as active code.
pub(super) fn is_smil_element(local: &str) -> bool {
    matches!(
        local,
        "set"
            | "animate"
            | "animatecolor"
            | "animatemotion"
            | "animatetransform"
            | "mpath"
            | "discard"
    )
}

/// Whether `local` is a legacy plugin/embed element stripped as active code.
pub(super) fn is_object_element(local: &str) -> bool {
    matches!(local, "object" | "embed" | "applet")
}

/// Whether `local` is an event handler (`on*`) or Declarative Shadow DOM
/// (`shadowroot*`) attribute unconditionally dropped from every element.
pub(super) fn is_universal_dropped_attr(local: &str) -> bool {
    (local.starts_with("on") && local.len() > 2) || local.starts_with("shadowroot")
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

/// Extracts external `SYSTEM` / `PUBLIC` system-identifier URLs from an XML
/// `<!DOCTYPE ...>` declaration body (before any `[...]` internal subset).
pub(super) fn extract_doctype_external_urls(doctype_body: &str) -> Vec<String> {
    let header = slice_doctype_header(doctype_body);
    let mut urls = Vec::new();
    let mut rest = header.trim();
    // Skip the root element name token.
    if let Some(ws) = rest.find(char::is_whitespace) {
        rest = rest[ws..].trim_start();
    } else {
        return urls;
    }
    if let Some(after_sys) = strip_ascii_keyword(rest, "SYSTEM") {
        if let Some((sys_id, _)) = read_quoted_literal(after_sys)
            && !sys_id.trim().is_empty()
        {
            urls.push(sys_id.trim().to_owned());
        }
    } else if let Some(after_pub) = strip_ascii_keyword(rest, "PUBLIC")
        && let Some((_, after_pub_id)) = read_quoted_literal(after_pub)
        && let Some((sys_id, _)) = read_quoted_literal(after_pub_id)
        && !sys_id.trim().is_empty()
    {
        urls.push(sys_id.trim().to_owned());
    }
    urls
}

fn slice_doctype_header(body: &str) -> &str {
    let bytes = body.as_bytes();
    let mut quote: Option<u8> = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'[' {
            return &body[..idx];
        }
    }
    body
}

fn strip_ascii_keyword<'a>(input: &'a str, kw: &str) -> Option<&'a str> {
    let prefix = input.get(..kw.len())?;
    if !prefix.eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &input[kw.len()..];
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim_start())
}

fn read_quoted_literal(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    let quote = trimmed.bytes().next()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let after_open = &trimmed[1..];
    let end = after_open.find(char::from(quote))?;
    Some((&after_open[..end], &after_open[end + 1..]))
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
/// `vbscript:`, or a `data:` URI outside the strict static image/font/media
/// allowlist or empty inert `data:,`).
pub(super) fn is_dangerous_scheme(scheme: &str, raw: &str) -> bool {
    if matches!(scheme, "javascript" | "vbscript") {
        return true;
    }
    if scheme == "data" {
        let cleaned: String = raw.chars().filter(|c| !c.is_ascii_control()).collect();
        let after_colon = cleaned
            .split_once(':')
            .map_or("", |(_, rest)| rest.trim_start());
        let Some((raw_meta, body)) = after_colon.split_once(',') else {
            return true;
        };
        let meta = raw_meta.trim();
        if meta.is_empty() {
            return !body.trim().is_empty();
        }
        let media_type = meta
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media_type.is_empty() {
            return true;
        }
        let safe = matches!(
            media_type.as_str(),
            "image/png"
                | "image/jpeg"
                | "image/jpg"
                | "image/gif"
                | "image/webp"
                | "image/avif"
                | "image/bmp"
                | "image/x-icon"
                | "image/vnd.microsoft.icon"
                | "font/woff2"
                | "font/woff"
                | "font/ttf"
                | "font/otf"
                | "application/font-woff"
                | "application/font-woff2"
                | "audio/mpeg"
                | "audio/mp3"
                | "audio/ogg"
                | "audio/wav"
                | "audio/webm"
                | "audio/mp4"
                | "audio/aac"
                | "audio/flac"
                | "video/mp4"
                | "video/webm"
                | "video/ogg"
        );
        return !safe;
    }
    false
}

/// Neutralizes every raw `<` inside an HTML `<style>` element (the sole
/// remaining element whose text `HtmlSerializer` writes unescaped), while
/// preserving `>` combinators (`div > p`, `body > p`).
///
/// Replaces `<` inside CSS `/* ... */` comments with a space and escapes `<`
/// (and `\<`) inside CSS strings or outside comments as `\3c `.
pub(super) fn neutralize_html_style_lt(css: &str) -> Cow<'_, str> {
    if !css.contains('<') {
        return Cow::Borrowed(css);
    }
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len() + 16);
    let mut i = 0;

    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = copy_comment_neutralizing_lt(css, i, &mut out);
        } else if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = copy_string_neutralizing_lt(css, i, &mut out);
        } else if bytes[i] == b'\\' {
            i = copy_escape_neutralizing_lt(css, i, &mut out);
        } else if bytes[i] == b'<' {
            out.push_str("\\3c ");
            i += 1;
        } else {
            let ch = next_char(css, i);
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Cow::Owned(out)
}

fn copy_comment_neutralizing_lt(css: &str, start: usize, out: &mut String) -> usize {
    let bytes = css.as_bytes();
    out.push_str("/*");
    let mut i = start + 2;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
            out.push_str("*/");
            return i + 2;
        }
        if bytes[i] == b'<' {
            out.push(' ');
            i += 1;
        } else {
            let ch = next_char(css, i);
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    i
}

fn copy_string_neutralizing_lt(css: &str, start: usize, out: &mut String) -> usize {
    let bytes = css.as_bytes();
    let quote = bytes[start];
    out.push(char::from(quote));
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = copy_escape_neutralizing_lt(css, i, out);
        } else if bytes[i] == quote {
            out.push(char::from(quote));
            return i + 1;
        } else if bytes[i] == b'<' {
            out.push_str("\\3c ");
            i += 1;
        } else {
            let ch = next_char(css, i);
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    i
}

fn copy_escape_neutralizing_lt(css: &str, start: usize, out: &mut String) -> usize {
    let bytes = css.as_bytes();
    if bytes.get(start + 1) == Some(&b'<') {
        out.push_str("\\3c ");
        return start + 2;
    }
    out.push('\\');
    if start + 1 < bytes.len() {
        let ch = next_char(css, start + 1);
        out.push(ch);
        start + 1 + ch.len_utf8()
    } else {
        start + 1
    }
}

fn next_char(s: &str, byte_idx: usize) -> char {
    s[byte_idx..].chars().next().unwrap_or('\0')
}
