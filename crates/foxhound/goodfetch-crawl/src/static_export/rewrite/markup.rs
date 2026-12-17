//! Pure HTML/XML attribute escaping, scheme classification, `srcset` splitting,
//! and meta-refresh / XML processing-instruction attribute extraction for
//! static HTML folder sanitization (#4867).

use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_extractor::decode_attribute_value;
use goodfetch_protocol::foxhound::static_export::{StaticMissingReason, StaticResourceKind};
use lol_html::html_content::ContentType;
use lol_html::send::Element;

use crate::sync::Mutex;

use super::super::namespace::resolve_url;
use super::{MissingCollector, RefOutcome, RewriteState, rewrite_css_text};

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

/// Replaces XML `<![CDATA[...]]>` sections outside comments, processing
/// instructions, and tag markup with character-escaped text (`&amp;`, `&lt;`,
/// `&gt;`) so `lol_html`'s HTML5 tokenizer cannot truncate CDATA on `>` inside
/// standalone XML/SVG documents.
pub(super) fn normalize_xml_cdata(input: &[u8]) -> Cow<'_, [u8]> {
    if !input.windows(9).any(|w| w == b"<![CDATA[") {
        return Cow::Borrowed(input);
    }
    let mut out = Vec::with_capacity(input.len() + 32);
    let mut i = 0;
    while i < input.len() {
        if input[i..].starts_with(b"<![CDATA[") {
            let body_start = i + 9;
            let (body, next_i) = match find_bytes(&input[body_start..], b"]]>") {
                Some(rel) => (&input[body_start..body_start + rel], body_start + rel + 3),
                None => (&input[body_start..], input.len()),
            };
            push_xml_escaped(&mut out, body);
            i = next_i;
        } else if input[i..].starts_with(b"<!--") {
            let end =
                find_bytes(&input[i + 4..], b"-->").map_or(input.len(), |rel| i + 4 + rel + 3);
            out.extend_from_slice(&input[i..end]);
            i = end;
        } else if input[i..].starts_with(b"<?") {
            let end = find_bytes(&input[i + 2..], b"?>").map_or(input.len(), |rel| i + 2 + rel + 2);
            out.extend_from_slice(&input[i..end]);
            i = end;
        } else if input[i] == b'<' {
            let end = scan_xml_tag_end(input, i);
            out.extend_from_slice(&input[i..end]);
            i = end;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn scan_xml_tag_end(input: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < input.len() {
        let b = input[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return i + 1;
        }
        i += 1;
    }
    input.len()
}

fn push_xml_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        match b {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            _ => out.push(b),
        }
    }
}

/// Returns every attribute name on `el` whose XML local name is `href`
/// (`href`, `xlink:href`, `x:href`, etc.).
pub(super) fn href_attr_names(el: &Element<'_, '_>) -> Vec<String> {
    el.attributes()
        .iter()
        .filter_map(|attr| {
            let name = attr.name();
            let lower = name.to_ascii_lowercase();
            (xml_local_name(&lower) == "href").then_some(name)
        })
        .collect()
}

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

/// Removes `el`. In standalone XML/SVG (`is_xml_self_closing == true`),
/// `lol_html` does not treat `/>` on XML-prefixed tags as empty, so
/// `remove_and_keep_content` removes only the start tag without discarding
/// trailing sibling SVG markup. In HTML5 (where `/>` on non-void elements is
/// decorative and void/foreign empty elements already report
/// `can_have_content() == false`), `el.remove()` safely removes the element
/// and its body.
pub(super) fn remove_element(el: &mut Element<'_, '_>, is_xml_self_closing: bool) {
    if is_xml_self_closing {
        el.remove_and_keep_content();
    } else {
        el.remove();
    }
}

/// Removes active/base/noscript/SMIL elements (matched by XML local name) and
/// records any stripped script/object/SMIL external references.
pub(super) fn handle_removed_element(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    local_tag: &str,
    is_xml_self_closing: bool,
) -> bool {
    match local_tag {
        "base" | "noscript" => {
            remove_element(el, is_xml_self_closing);
            true
        }
        "script" => {
            let mut ref_attr = decoded_attr(el, "src");
            if ref_attr.is_none() {
                for name in href_attr_names(el) {
                    if let Some(val) = decoded_attr(el, &name) {
                        ref_attr = Some(val);
                        break;
                    }
                }
            }
            if let Some(src) = ref_attr {
                let mut guard = state.lock();
                let resolved = resolve_url(&guard.effective_base, &src)
                    .map_or_else(|| src.trim().to_owned(), |(u, _)| u);
                guard.record_missing(
                    resolved,
                    StaticResourceKind::ScriptStripped,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            remove_element(el, is_xml_self_closing);
            true
        }
        "object" | "embed" | "applet" => {
            let ref_attr = decoded_attr(el, "data")
                .or_else(|| decoded_attr(el, "src"))
                .or_else(|| decoded_attr(el, "codebase"));
            if let Some(raw) = ref_attr {
                let mut guard = state.lock();
                let resolved = resolve_url(&guard.effective_base, &raw)
                    .map_or_else(|| raw.trim().to_owned(), |(u, _)| u);
                guard.record_missing(
                    resolved,
                    StaticResourceKind::Other,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            remove_element(el, is_xml_self_closing);
            true
        }
        "set" | "animate" | "animatemotion" | "animatetransform" | "mpath" | "discard" => {
            let mut attrs: Vec<String> = vec!["to".to_owned(), "from".to_owned()];
            attrs.extend(href_attr_names(el));
            for attr_name in attrs {
                if let Some(raw) = decoded_attr(el, &attr_name) {
                    let trimmed = raw.trim();
                    if normalized_scheme(trimmed).is_some() {
                        let mut guard = state.lock();
                        let resolved = resolve_url(&guard.effective_base, trimmed)
                            .map_or_else(|| trimmed.to_owned(), |(u, _)| u);
                        guard.record_missing(
                            resolved,
                            StaticResourceKind::Other,
                            StaticMissingReason::ActiveCodeRemoved,
                        );
                    }
                }
            }
            remove_element(el, is_xml_self_closing);
            true
        }
        _ => false,
    }
}

/// Strips inline event handlers (`on*`), `ping`, `attributionsrc`, and
/// sanitizes `style` and SVG presentation `url()` attributes, matching every
/// attribute by its XML local name.
pub(super) fn strip_universal_attrs(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let mut to_remove: Vec<String> = Vec::new();
    let mut ping_urls: Vec<String> = Vec::new();
    let mut css_attrs: Vec<(String, String)> = Vec::new();

    for attr in el.attributes() {
        let name = attr.name();
        let lower = name.to_ascii_lowercase();
        let local = xml_local_name(&lower);
        if local.starts_with("on") && local.len() > 2 {
            to_remove.push(name);
        } else if local == "ping" {
            let raw = attr.value();
            let decoded = decode_attribute_value(&raw);
            for token in decoded.split_ascii_whitespace() {
                ping_urls.push(token.to_owned());
            }
            to_remove.push(name);
        } else if local == "attributionsrc" {
            let raw = attr.value();
            let decoded = decode_attribute_value(&raw);
            if !decoded.trim().is_empty() {
                ping_urls.push(decoded.trim().to_owned());
            }
            to_remove.push(name);
        } else if local == "style" {
            let raw = attr.value();
            css_attrs.push((name, decode_attribute_value(&raw).into_owned()));
        } else if SVG_PRESENTATION_URL_ATTRS.contains(&local) {
            let raw = attr.value();
            let decoded = decode_attribute_value(&raw);
            if decoded.contains('(') || decoded.contains('\\') {
                css_attrs.push((name, decoded.into_owned()));
            }
        }
    }

    for name in to_remove {
        el.remove_attribute(&name);
    }

    if !ping_urls.is_empty() {
        let mut guard = state.lock();
        for raw in ping_urls {
            let resolved = resolve_url(&guard.effective_base, &raw).map_or(raw, |(u, _)| u);
            guard.record_missing(
                resolved,
                StaticResourceKind::Other,
                StaticMissingReason::ExternalReferenceStripped,
            );
        }
    }

    for (attr_name, css) in css_attrs {
        let rewritten = {
            let mut guard = state.lock();
            let base = guard.effective_base.clone();
            let local_path = guard.local_path.clone();
            let ns = Arc::clone(&guard.ns);
            let mut local_missing = MissingCollector::default();
            let out = rewrite_css_text(&css, &base, &local_path, &ns, &mut local_missing);
            for item in local_missing.into_vec() {
                guard.record_missing(item.url, item.kind, item.reason);
            }
            out
        };
        set_escaped_attr(el, &attr_name, &rewritten);
    }
}

/// Records all candidate URLs from a stripped `imagesrcset` attribute.
pub(super) fn record_stripped_srcset(
    state: &Arc<Mutex<RewriteState>>,
    srcset: &str,
    kind: StaticResourceKind,
) {
    let mut rest = srcset.trim();
    while !rest.is_empty() {
        let (candidate, next) = split_next_srcset_candidate(rest);
        rest = next;
        let candidate = candidate.trim();
        if candidate.is_empty() {
            continue;
        }
        let url_part = match candidate.find(char::is_whitespace) {
            Some(idx) => &candidate[..idx],
            None => candidate,
        };
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, url_part)
            .map_or_else(|| url_part.to_owned(), |(u, _)| u);
        guard.record_missing(
            resolved,
            kind,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
}

/// Rewrites captured `srcset` candidates to relative paths and strips
/// uncaptured/active candidates.
pub(super) fn rewrite_srcset(
    state: &Arc<Mutex<RewriteState>>,
    srcset: &str,
    kind: StaticResourceKind,
) -> String {
    let mut kept = Vec::new();
    let mut rest = srcset.trim();
    while !rest.is_empty() {
        let (candidate, next) = split_next_srcset_candidate(rest);
        rest = next;
        let candidate = candidate.trim();
        if candidate.is_empty() {
            continue;
        }
        let (url_part, descriptor) = match candidate.find(char::is_whitespace) {
            Some(idx) => (&candidate[..idx], candidate[idx..].trim()),
            None => (candidate, ""),
        };
        let outcome = state.lock().rewrite_ref(url_part, kind, false, true);
        match outcome {
            RefOutcome::Keep => kept.push(candidate.to_owned()),
            RefOutcome::Rewritten(rel) => {
                if descriptor.is_empty() {
                    kept.push(rel);
                } else {
                    kept.push(format!("{rel} {descriptor}"));
                }
            }
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {}
        }
    }
    kept.join(", ")
}

/// Strips `<meta http-equiv="refresh">` elements and records their target URL.
pub(super) fn handle_meta(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    is_xml_self_closing: bool,
) {
    let is_refresh =
        decoded_attr(el, "http-equiv").is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"));
    if !is_refresh {
        return;
    }
    if let Some(content) = decoded_attr(el, "content")
        && let Some(target) = extract_meta_refresh_url(&content)
    {
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, &target).map_or(target, |(u, _)| u);
        guard.record_missing(
            resolved,
            StaticResourceKind::Document,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    remove_element(el, is_xml_self_closing);
}

/// Rewrites or strips every `href` / `*:href` attribute on `<a>`, `<area>`,
/// and `MathML` elements.
pub(super) fn handle_anchor(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let mut badged = false;
    for attr_name in href_attr_names(el) {
        rewrite_anchor_attr(state, el, &attr_name, &mut badged);
    }
}

fn rewrite_anchor_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
    badged: &mut bool,
) {
    let Some(raw_href) = decoded_attr(el, attr_name) else {
        return;
    };
    let outcome = state
        .lock()
        .rewrite_ref(&raw_href, StaticResourceKind::Document, true, true);
    match outcome {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => set_escaped_attr(el, attr_name, &rel),
        RefOutcome::Missing(url) => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-missing", &url);
            set_escaped_attr(el, "aria-disabled", "true");
            if !*badged {
                append_missing_badge(el, &url);
                *badged = true;
            }
        }
        RefOutcome::ActiveRemoved => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-stripped", "active");
        }
    }
}

/// Rewrites `src` and `srcset` on `<img>` / `<source>`.
pub(super) fn handle_img_or_source(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    kind: StaticResourceKind,
    show_badge: bool,
) {
    rewrite_or_strip_attr(state, el, "src", kind, show_badge, true);
    if let Some(srcset) = decoded_attr(el, "srcset") {
        let rewritten = rewrite_srcset(state, &srcset, kind);
        if rewritten.is_empty() {
            el.remove_attribute("srcset");
        } else {
            set_escaped_attr(el, "srcset", &rewritten);
        }
    }
}

/// Rewrites or strips one URL-bearing attribute according to `allow_data`.
pub(super) fn rewrite_or_strip_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
    kind: StaticResourceKind,
    show_badge: bool,
    allow_data: bool,
) {
    let Some(raw) = decoded_attr(el, attr_name) else {
        return;
    };
    let outcome = state.lock().rewrite_ref(&raw, kind, false, allow_data);
    match outcome {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => set_escaped_attr(el, attr_name, &rel),
        RefOutcome::Missing(url) => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-missing", &url);
            if show_badge {
                append_missing_badge(el, &url);
            }
        }
        RefOutcome::ActiveRemoved => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-stripped", "active");
        }
    }
}

/// Unconditionally strips an external submission attribute (`action`,
/// `formaction`) and records its resolved target.
pub(super) fn strip_external_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
) {
    let Some(raw) = decoded_attr(el, attr_name) else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return;
    }
    let resolved = {
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, trimmed)
            .map_or_else(|| trimmed.to_owned(), |(u, _)| u);
        let reason = if normalized_scheme(trimmed)
            .is_some_and(|scheme| is_dangerous_scheme(&scheme, trimmed))
        {
            StaticMissingReason::ActiveCodeRemoved
        } else {
            StaticMissingReason::ExternalReferenceStripped
        };
        guard.record_missing(resolved.clone(), StaticResourceKind::Other, reason);
        resolved
    };
    el.remove_attribute(attr_name);
    set_escaped_attr(el, "data-goodfetch-missing", &resolved);
}
