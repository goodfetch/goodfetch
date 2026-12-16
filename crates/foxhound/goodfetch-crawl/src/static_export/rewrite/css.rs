//! CSS Syntax Level 3 escape-aware sanitizer and rewriter (`@import`,
//! `url(...)`, `image-set(...)`, `-webkit-image-set(...)`, `src(...)`) for
//! static HTML folder exports (#4867).

use goodfetch_protocol::foxhound::static_export::{StaticMissingReason, StaticResourceKind};

use super::super::namespace::{Namespace, relative_link, resolve_url};
use super::{MissingCollector, is_dangerous_scheme, normalized_scheme};

/// Sanitizes CSS text (external stylesheets, `<style>`, inline `style`, or SVG
/// presentation attributes), rewriting captured `@import`/`url(...)`/
/// `image-set(...)`/`-webkit-image-set(...)`/`src(...)` references to local
/// relative paths and stripping uncaptured or active network references.
pub(in crate::static_export) fn rewrite_css_text(
    css: &str,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0;

    while i < bytes.len() {
        // Preserve CSS comments without interpreting URLs inside them.
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let end = find_comment_end(bytes, i + 2);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        // Preserve string literals outside `@import` / `url()` / `image-set()` / `src()`.
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let end = find_string_end(bytes, i);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        // Handle `@`-rules (with CSS escape decoding so `@\69mport` is caught).
        if bytes[i] == b'@' {
            if let Some((kw, kw_end)) = read_css_ident(css, i + 1) {
                if kw.eq_ignore_ascii_case("import") {
                    i = rewrite_css_import(
                        css, i, kw_end, base_url, local_path, ns, missing, &mut out,
                    );
                    continue;
                }
                out.push_str(&css[i..kw_end]);
                i = kw_end;
                continue;
            }
            out.push('@');
            i += 1;
            continue;
        }
        // Tokenize identifiers and functions completely (with CSS escape decoding).
        if let Some((ident, ident_end)) = read_css_ident(css, i) {
            if bytes.get(ident_end) == Some(&b'(') {
                let lower = ident.to_ascii_lowercase();
                let open_end = ident_end + 1;
                match lower.as_str() {
                    "url" => {
                        i = rewrite_css_url(
                            css, open_end, base_url, local_path, ns, missing, &mut out,
                        );
                    }
                    "image-set" | "-webkit-image-set" => {
                        i = rewrite_css_image_set(
                            css, &lower, open_end, base_url, local_path, ns, missing, &mut out,
                        );
                    }
                    "image" | "cross-fade" | "-webkit-cross-fade" => {
                        i = rewrite_css_image_fn(
                            css, &lower, open_end, base_url, local_path, ns, missing, &mut out,
                        );
                    }
                    "src" => {
                        i = rewrite_css_src(
                            css, open_end, base_url, local_path, ns, missing, &mut out,
                        );
                    }
                    "expression" => {
                        i = find_matching_paren(bytes, open_end);
                        out.push_str("none");
                    }
                    _ => {
                        out.push_str(&css[i..open_end]);
                        i = open_end;
                    }
                }
            } else {
                out.push_str(&css[i..ident_end]);
                i = ident_end;
            }
            continue;
        }
        // Copy one UTF-8 char.
        let ch = css[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "CSS rewriter passes document context slices explicitly without allocating a wrapper struct"
)]
fn rewrite_css_import(
    css: &str,
    start: usize,
    kw_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let stmt_end = find_import_end(bytes, start);
    let after_kw = skip_ws_and_comments(bytes, kw_end);
    let (raw_url, tail_start) =
        if after_kw < stmt_end && (bytes[after_kw] == b'"' || bytes[after_kw] == b'\'') {
            let end = find_string_end(bytes, after_kw).min(stmt_end);
            (Some(unescape_css_string(&css[after_kw..end])), end)
        } else if after_kw < stmt_end
            && let Some((fn_name, fn_end)) = read_css_ident(css, after_kw)
            && fn_end < stmt_end
            && bytes.get(fn_end) == Some(&b'(')
            && (fn_name.eq_ignore_ascii_case("url") || fn_name.eq_ignore_ascii_case("src"))
        {
            let paren_end = find_matching_paren(bytes, fn_end + 1).min(stmt_end);
            let inner_end = trim_closing_paren(bytes, fn_end + 1, paren_end);
            let parsed = parse_url_or_src_inner(&css[fn_end + 1..inner_end]);
            (Some(parsed), paren_end)
        } else {
            (None, stmt_end)
        };

    if let Some(raw_url) = raw_url {
        let rewritten = resolve_css_target(
            &raw_url,
            base_url,
            local_path,
            ns,
            missing,
            StaticResourceKind::Stylesheet,
            false,
        );
        if let Some(local_target) = rewritten {
            let tail = rewrite_css_text(
                &css[tail_start..stmt_end],
                base_url,
                local_path,
                ns,
                missing,
            );
            out.push_str("@import \"");
            out.push_str(&escape_css_string(&local_target));
            out.push('"');
            out.push_str(&tail);
        } else {
            out.push_str("/* goodfetch-missing-import */");
        }
    } else {
        out.push_str("/* goodfetch-stripped-import */");
    }
    stmt_end
}

fn rewrite_css_url(
    css: &str,
    open_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let close_end = find_matching_paren(bytes, open_end);
    let inner_end = trim_closing_paren(bytes, open_end, close_end);
    let raw_url = parse_url_or_src_inner(&css[open_end..inner_end]);
    let kind = infer_css_asset_kind(&raw_url);
    match resolve_css_target(&raw_url, base_url, local_path, ns, missing, kind, true) {
        Some(target) if is_safe_unquoted_fragment(&target) => {
            out.push_str("url(");
            out.push_str(&target);
            out.push(')');
        }
        Some(target) => {
            out.push_str("url(\"");
            out.push_str(&escape_css_string(&target));
            out.push_str("\")");
        }
        None => {
            out.push_str("url(\"data:,\")");
        }
    }
    close_end
}

fn rewrite_css_src(
    css: &str,
    open_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let close_end = find_matching_paren(bytes, open_end);
    let inner_end = trim_closing_paren(bytes, open_end, close_end);
    let inner = &css[open_end..inner_end];
    let inner_bytes = inner.as_bytes();
    let arg_start = skip_ws_and_comments(inner_bytes, 0);
    // CSS Values 4 `src()` accepts a string (or string-producing function); fail
    // closed to `src("data:,")` on non-literal arguments like `var(...)`.
    if arg_start < inner_bytes.len()
        && (inner_bytes[arg_start] == b'"' || inner_bytes[arg_start] == b'\'')
    {
        let str_end = find_string_end(inner_bytes, arg_start);
        let raw_url = unescape_css_string(&inner[arg_start..str_end]);
        let kind = infer_css_asset_kind(&raw_url);
        match resolve_css_target(&raw_url, base_url, local_path, ns, missing, kind, true) {
            Some(target) => {
                out.push_str("src(\"");
                out.push_str(&escape_css_string(&target));
                out.push_str("\")");
            }
            None => out.push_str("src(\"data:,\")"),
        }
    } else {
        out.push_str("src(\"data:,\")");
    }
    close_end
}

#[expect(
    clippy::too_many_arguments,
    reason = "CSS rewriter passes document context slices explicitly without allocating a wrapper struct"
)]
fn rewrite_css_image_set(
    css: &str,
    normalized_name: &str,
    open_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let close_end = find_matching_paren(bytes, open_end);
    let inner_end = trim_closing_paren(bytes, open_end, close_end);
    let has_close = inner_end < close_end;

    out.push_str(normalized_name);
    out.push('(');

    let mut i = open_end;
    while i < inner_end {
        if i + 1 < inner_end && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let end = find_comment_end(bytes, i + 2).min(inner_end);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        // Top-level bare quoted strings inside `image-set()` are image URLs.
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let end = find_string_end(bytes, i).min(inner_end);
            let raw_url = unescape_css_string(&css[i..end]);
            match resolve_css_target(
                &raw_url,
                base_url,
                local_path,
                ns,
                missing,
                StaticResourceKind::Image,
                true,
            ) {
                Some(target) => {
                    out.push('"');
                    out.push_str(&escape_css_string(&target));
                    out.push('"');
                }
                None => out.push_str("\"data:,\""),
            }
            i = end;
            continue;
        }
        if let Some((ident, ident_end)) = read_css_ident(&css[..inner_end], i) {
            if ident_end < inner_end && bytes[ident_end] == b'(' {
                i = rewrite_image_set_function(
                    &css[..inner_end],
                    i,
                    &ident,
                    ident_end + 1,
                    base_url,
                    local_path,
                    ns,
                    missing,
                    out,
                );
            } else {
                out.push_str(&css[i..ident_end]);
                i = ident_end;
            }
            continue;
        }
        let ch = css[i..inner_end].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    if has_close {
        out.push(')');
    }
    close_end
}

#[expect(
    clippy::too_many_arguments,
    reason = "CSS rewriter passes document context slices explicitly without allocating a wrapper struct"
)]
fn rewrite_image_set_function(
    slice: &str,
    ident_start: usize,
    ident: &str,
    fn_open_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = slice.as_bytes();
    let lower = ident.to_ascii_lowercase();
    match lower.as_str() {
        "url" => rewrite_css_url(slice, fn_open_end, base_url, local_path, ns, missing, out),
        "src" => rewrite_css_src(slice, fn_open_end, base_url, local_path, ns, missing, out),
        "image-set" | "-webkit-image-set" => rewrite_css_image_set(
            slice,
            &lower,
            fn_open_end,
            base_url,
            local_path,
            ns,
            missing,
            out,
        ),
        // Preserve `type("image/png")` MIME descriptors verbatim.
        "type" => {
            let fn_close = find_matching_paren(bytes, fn_open_end);
            out.push_str("type(");
            out.push_str(&slice[fn_open_end..fn_close]);
            fn_close
        }
        "expression" => {
            out.push_str("none");
            find_matching_paren(bytes, fn_open_end)
        }
        name if is_pure_gradient_fn(name) => {
            let fn_close = find_matching_paren(bytes, fn_open_end);
            let fn_inner_end = trim_closing_paren(bytes, fn_open_end, fn_close);
            out.push_str(name);
            out.push('(');
            out.push_str(&rewrite_css_text(
                &slice[fn_open_end..fn_inner_end],
                base_url,
                local_path,
                ns,
                missing,
            ));
            if fn_inner_end < fn_close {
                out.push(')');
            }
            fn_close
        }
        _ => {
            let fn_close = find_matching_paren(bytes, fn_open_end);
            missing.record(
                slice[ident_start..fn_close].trim().to_owned(),
                local_path,
                StaticResourceKind::Image,
                StaticMissingReason::ExternalReferenceStripped,
            );
            out.push_str("\"data:,\"");
            fn_close
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CSS rewriter passes document context slices explicitly without allocating a wrapper struct"
)]
fn rewrite_css_image_fn(
    css: &str,
    normalized_name: &str,
    open_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let close_end = find_matching_paren(bytes, open_end);
    let inner_end = trim_closing_paren(bytes, open_end, close_end);
    let has_close = inner_end < close_end;

    out.push_str(normalized_name);
    out.push('(');

    let mut i = open_end;
    while i < inner_end {
        if i + 1 < inner_end && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let end = find_comment_end(bytes, i + 2).min(inner_end);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let end = find_string_end(bytes, i).min(inner_end);
            let raw_url = unescape_css_string(&css[i..end]);
            match resolve_css_target(
                &raw_url,
                base_url,
                local_path,
                ns,
                missing,
                StaticResourceKind::Image,
                true,
            ) {
                Some(target) => {
                    out.push('"');
                    out.push_str(&escape_css_string(&target));
                    out.push('"');
                }
                None => out.push_str("\"data:,\""),
            }
            i = end;
            continue;
        }
        if let Some((ident, ident_end)) = read_css_ident(&css[..inner_end], i) {
            if ident_end < inner_end && bytes[ident_end] == b'(' {
                i = rewrite_nested_image_fn(
                    &css[..inner_end],
                    i,
                    &ident,
                    ident_end + 1,
                    base_url,
                    local_path,
                    ns,
                    missing,
                    out,
                );
            } else {
                out.push_str(&css[i..ident_end]);
                i = ident_end;
            }
            continue;
        }
        let ch = css[i..inner_end].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    if has_close {
        out.push(')');
    }
    close_end
}

#[expect(
    clippy::too_many_arguments,
    reason = "CSS rewriter passes document context slices explicitly without allocating a wrapper struct"
)]
fn rewrite_nested_image_fn(
    slice: &str,
    ident_start: usize,
    ident: &str,
    fn_open_end: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = slice.as_bytes();
    let lower = ident.to_ascii_lowercase();
    match lower.as_str() {
        "url" => rewrite_css_url(slice, fn_open_end, base_url, local_path, ns, missing, out),
        "src" => rewrite_css_src(slice, fn_open_end, base_url, local_path, ns, missing, out),
        "image-set" | "-webkit-image-set" => rewrite_css_image_set(
            slice,
            &lower,
            fn_open_end,
            base_url,
            local_path,
            ns,
            missing,
            out,
        ),
        "image" | "cross-fade" | "-webkit-cross-fade" => rewrite_css_image_fn(
            slice,
            &lower,
            fn_open_end,
            base_url,
            local_path,
            ns,
            missing,
            out,
        ),
        "expression" => {
            out.push_str("none");
            find_matching_paren(bytes, fn_open_end)
        }
        name if is_pure_gradient_fn(name) || is_pure_color_or_math_fn(name) => {
            let fn_close = find_matching_paren(bytes, fn_open_end);
            let fn_inner_end = trim_closing_paren(bytes, fn_open_end, fn_close);
            out.push_str(name);
            out.push('(');
            out.push_str(&rewrite_css_text(
                &slice[fn_open_end..fn_inner_end],
                base_url,
                local_path,
                ns,
                missing,
            ));
            if fn_inner_end < fn_close {
                out.push(')');
            }
            fn_close
        }
        _ => {
            let fn_close = find_matching_paren(bytes, fn_open_end);
            missing.record(
                slice[ident_start..fn_close].trim().to_owned(),
                local_path,
                StaticResourceKind::Image,
                StaticMissingReason::ExternalReferenceStripped,
            );
            out.push_str("url(\"data:,\")");
            fn_close
        }
    }
}

fn is_pure_gradient_fn(lower: &str) -> bool {
    matches!(
        lower,
        "linear-gradient"
            | "radial-gradient"
            | "conic-gradient"
            | "repeating-linear-gradient"
            | "repeating-radial-gradient"
            | "repeating-conic-gradient"
            | "-webkit-linear-gradient"
            | "-webkit-radial-gradient"
            | "-webkit-repeating-linear-gradient"
            | "-webkit-repeating-radial-gradient"
    )
}

fn is_pure_color_or_math_fn(lower: &str) -> bool {
    matches!(
        lower,
        "rgb"
            | "rgba"
            | "hsl"
            | "hsla"
            | "hwb"
            | "lab"
            | "lch"
            | "oklab"
            | "oklch"
            | "color"
            | "color-mix"
            | "light-dark"
            | "calc"
            | "min"
            | "max"
            | "clamp"
    )
}

fn parse_url_or_src_inner(inner: &str) -> String {
    let bytes = inner.as_bytes();
    let start = skip_ws_and_comments(bytes, 0);
    if start >= bytes.len() {
        return String::new();
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let end = find_string_end(bytes, start);
        unescape_css_string(&inner[start..end])
    } else {
        let trimmed = inner[start..].trim_end();
        if trimmed.is_empty() {
            return String::new();
        }
        unescape_css_unquoted(trimmed)
    }
}

fn is_safe_unquoted_fragment(target: &str) -> bool {
    target.starts_with('#')
        && !target
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'(' | b')' | b'\\'))
}

fn resolve_css_target(
    raw_url: &str,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    kind: StaticResourceKind,
    allow_data: bool,
) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Some(trimmed.to_owned());
    }
    if let Some(scheme) = normalized_scheme(trimmed) {
        if is_dangerous_scheme(&scheme, trimmed) {
            missing.record(
                trimmed.to_owned(),
                local_path,
                kind,
                StaticMissingReason::ActiveCodeRemoved,
            );
            return None;
        }
        if scheme == "data" {
            if allow_data {
                return Some(trimmed.to_owned());
            }
            missing.record(
                trimmed.to_owned(),
                local_path,
                kind,
                StaticMissingReason::ActiveCodeRemoved,
            );
            return None;
        }
        if !matches!(scheme.as_str(), "http" | "https") {
            missing.record(
                trimmed.to_owned(),
                local_path,
                kind,
                StaticMissingReason::ExternalReferenceStripped,
            );
            return None;
        }
    }
    let Some((resolved, fragment)) = resolve_url(base_url, trimmed) else {
        missing.record(
            trimmed.to_owned(),
            local_path,
            kind,
            StaticMissingReason::ExternalReferenceStripped,
        );
        return None;
    };
    if let Some(target_path) = ns.local_path_for(&resolved) {
        Some(relative_link(local_path, target_path, fragment.as_deref()))
    } else {
        let final_url = ns.resolve_final(&resolved);
        let reason = if ns.is_excluded(&resolved) {
            StaticMissingReason::Unauthorized
        } else {
            StaticMissingReason::NotCaptured
        };
        missing.record(final_url, local_path, kind, reason);
        None
    }
}

fn infer_css_asset_kind(url: &str) -> StaticResourceKind {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if ext.eq_ignore_ascii_case("woff2")
        || ext.eq_ignore_ascii_case("woff")
        || ext.eq_ignore_ascii_case("ttf")
        || ext.eq_ignore_ascii_case("otf")
        || ext.eq_ignore_ascii_case("eot")
    {
        StaticResourceKind::Font
    } else if ext.eq_ignore_ascii_case("css") {
        StaticResourceKind::Stylesheet
    } else {
        StaticResourceKind::Image
    }
}

/// Decodes one CSS Syntax Level 3 escape sequence starting at `backslash_pos`
/// (which must point to `b'\\'`). Returns `(decoded_char, next_byte_offset)`.
fn decode_css_escape(s: &str, backslash_pos: usize) -> (char, usize) {
    let bytes = s.as_bytes();
    let mut i = backslash_pos + 1;
    if i >= bytes.len() {
        return ('\u{FFFD}', i);
    }
    if bytes[i].is_ascii_hexdigit() {
        let mut val: u32 = 0;
        let mut digits = 0;
        while i < bytes.len() && digits < 6 && bytes[i].is_ascii_hexdigit() {
            let d = match bytes[i] {
                b'0'..=b'9' => u32::from(bytes[i] - b'0'),
                b'a'..=b'f' => u32::from(bytes[i] - b'a') + 10,
                b'A'..=b'F' => u32::from(bytes[i] - b'A') + 10,
                _ => 0,
            };
            val = (val << 4) | d;
            i += 1;
            digits += 1;
        }
        // Consume a single optional trailing CSS whitespace token.
        if i < bytes.len() {
            if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else if is_css_whitespace(bytes[i]) {
                i += 1;
            }
        }
        let ch = if val == 0 || (0xD800..=0xDFFF).contains(&val) || val > 0x10_FFFF {
            '\u{FFFD}'
        } else {
            char::from_u32(val).unwrap_or('\u{FFFD}')
        };
        return (ch, i);
    }
    let ch = s[i..].chars().next().unwrap_or('\u{FFFD}');
    (ch, i + ch.len_utf8())
}

fn is_css_newline(byte: u8) -> bool {
    matches!(byte, b'\n' | b'\r' | 0x0C)
}

fn is_css_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0C)
}

fn is_valid_escape_at(bytes: &[u8], pos: usize) -> bool {
    pos < bytes.len()
        && bytes[pos] == b'\\'
        && bytes.get(pos + 1).is_some_and(|&b| !is_css_newline(b))
}

fn is_ident_start_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn is_ident_byte(byte: u8) -> bool {
    is_ident_start_byte(byte) || byte.is_ascii_digit() || byte == b'-'
}

/// Checks CSS Syntax Level 3 §4.3.10 whether `bytes[pos..]` starts an ident
/// sequence, and if so consumes and escape-decodes the entire identifier.
fn read_css_ident(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let &first = bytes.get(start)?;
    let starts_ident = if first == b'-' {
        match bytes.get(start + 1).copied() {
            Some(b'-') => true,
            Some(next) if is_ident_start_byte(next) => true,
            Some(b'\\') => is_valid_escape_at(bytes, start + 1),
            _ => false,
        }
    } else if is_ident_start_byte(first) {
        true
    } else if first == b'\\' {
        is_valid_escape_at(bytes, start)
    } else {
        false
    };
    if !starts_ident {
        return None;
    }

    let mut out = String::new();
    let mut i = start;
    while i < bytes.len() {
        if is_ident_byte(bytes[i]) {
            let ch = s[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        } else if is_valid_escape_at(bytes, i) {
            let (ch, next) = decode_css_escape(s, i);
            out.push(ch);
            i = next;
        } else {
            break;
        }
    }
    Some((out, i))
}

fn unescape_css_string(quoted: &str) -> String {
    let trimmed = quoted.trim();
    let inner = if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        &trimmed[1..]
    } else {
        trimmed
    };
    unescape_css_body(inner, true)
}

fn unescape_css_unquoted(raw: &str) -> String {
    unescape_css_body(raw, false)
}

fn unescape_css_body(inner: &str, allow_line_continuation: bool) -> String {
    if !inner.contains('\\') {
        return inner.to_owned();
    }
    let bytes = inner.as_bytes();
    let mut out = String::with_capacity(inner.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if allow_line_continuation && i + 1 < bytes.len() && is_css_newline(bytes[i + 1]) {
                if bytes[i + 1] == b'\r' && i + 2 < bytes.len() && bytes[i + 2] == b'\n' {
                    i += 3;
                } else {
                    i += 2;
                }
                continue;
            }
            let (ch, next) = decode_css_escape(inner, i);
            out.push(ch);
            i = next;
            continue;
        }
        let ch = inner[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn trim_closing_paren(bytes: &[u8], open_end: usize, close_end: usize) -> usize {
    if close_end > open_end && bytes[close_end - 1] == b')' {
        close_end - 1
    } else {
        close_end
    }
}

fn find_comment_end(bytes: &[u8], mut i: usize) -> usize {
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn find_string_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
            } else {
                i = (i + 2).min(bytes.len());
            }
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        if is_css_newline(bytes[i]) {
            // Unescaped newline terminates a CSS bad-string token.
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn find_matching_paren(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1_usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = find_string_end(bytes, i);
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = find_comment_end(bytes, i + 2);
            continue;
        }
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'(' {
            depth += 1;
        } else if bytes[i] == b')' {
            depth -= 1;
        }
        i += 1;
    }
    i
}

/// Scans to the end of an `@import` at-rule statement (`;` inclusive, or
/// enclosing `{`/`}` exclusive at nesting depth 0), supporting multiline
/// `@import` rules and media/supports preludes.
fn find_import_end(bytes: &[u8], mut i: usize) -> usize {
    let mut paren_depth = 0_usize;
    let mut bracket_depth = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = find_string_end(bytes, i);
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = find_comment_end(bytes, i + 2);
            continue;
        }
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b';' if paren_depth == 0 && bracket_depth == 0 => return i + 1,
            b'{' | b'}' if paren_depth == 0 && bracket_depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if is_css_whitespace(bytes[i]) {
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = find_comment_end(bytes, i + 2);
        } else {
            break;
        }
    }
    i
}

fn escape_css_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\a ")
        .replace('\r', "\\d ")
}
