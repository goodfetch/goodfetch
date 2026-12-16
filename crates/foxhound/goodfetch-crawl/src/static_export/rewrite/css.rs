//! CSS sanitizer and rewriter (`@import`, `url(...)`, `image-set(...)`) for
//! static HTML folder exports (#4867).

use goodfetch_protocol::foxhound::static_export::{StaticMissingReason, StaticResourceKind};

use super::super::namespace::{Namespace, relative_link, resolve_url};
use super::{MissingCollector, is_dangerous_scheme, normalized_scheme};

/// Sanitizes CSS text (external stylesheets, `<style>`, or inline `style`),
/// rewriting captured `@import`/`url(...)`/`image-set(...)` references to local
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
        // Preserve string literals outside @import / url().
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let end = find_string_end(bytes, i);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        // Handle `@import` rules.
        if bytes[i] == b'@' && starts_with_ident_ci(&css[i + 1..], "import") {
            let next = rewrite_css_import(css, i, base_url, local_path, ns, missing, &mut out);
            i = next;
            continue;
        }
        // Handle `url(...)` functions (guarding against matching inside an identifier).
        if !is_ident_before(bytes, i) && starts_with_func_ci(&css[i..], "url") {
            let next = rewrite_css_url(css, i, base_url, local_path, ns, missing, &mut out);
            i = next;
            continue;
        }
        // Handle legacy IE `expression(...)` active CSS vector.
        if !is_ident_before(bytes, i) && starts_with_func_ci(&css[i..], "expression") {
            let end = find_matching_paren(bytes, i + "expression(".len());
            out.push_str("none");
            i = end;
            continue;
        }
        // Copy one UTF-8 char.
        let ch = css[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn rewrite_css_import(
    css: &str,
    start: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let stmt_end = find_import_end(bytes, start);
    let after_kw = skip_ws_and_comments(bytes, start + "@import".len());
    let (raw_url, tail_start) =
        if after_kw < stmt_end && (bytes[after_kw] == b'"' || bytes[after_kw] == b'\'') {
            let end = find_string_end(bytes, after_kw);
            let inner = unquote_css_string(&css[after_kw..end]);
            (Some(inner), end)
        } else if after_kw < stmt_end && starts_with_func_ci(&css[after_kw..], "url") {
            let paren_end = find_matching_paren(bytes, after_kw + 4);
            let inner_raw = &css[after_kw + 4..paren_end.saturating_sub(1)];
            (Some(unquote_css_string(inner_raw.trim())), paren_end)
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
        );
        if let Some(local_target) = rewritten {
            let tail = &css[tail_start..stmt_end];
            out.push_str("@import \"");
            out.push_str(&escape_css_string(&local_target));
            out.push('"');
            out.push_str(tail);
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
    start: usize,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    out: &mut String,
) -> usize {
    let bytes = css.as_bytes();
    let open_end = start + 4; // after `url(`
    let close_end = find_matching_paren(bytes, open_end);
    let inner_end = if close_end > open_end && bytes[close_end - 1] == b')' {
        close_end - 1
    } else {
        close_end
    };
    let raw_url = unquote_css_string(css[open_end..inner_end].trim());
    let kind = infer_css_asset_kind(&raw_url);
    match resolve_css_target(&raw_url, base_url, local_path, ns, missing, kind) {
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

fn resolve_css_target(
    raw_url: &str,
    base_url: &str,
    local_path: &str,
    ns: &Namespace,
    missing: &mut MissingCollector,
    kind: StaticResourceKind,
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
            return Some(trimmed.to_owned());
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
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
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

fn find_import_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = find_string_end(bytes, i);
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = find_comment_end(bytes, i + 2);
            continue;
        }
        if bytes[i] == b';' {
            return i + 1;
        }
        if bytes[i] == b'\n' || bytes[i] == b'}' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = find_comment_end(bytes, i + 2);
        } else {
            break;
        }
    }
    i
}

fn is_ident_before(bytes: &[u8], pos: usize) -> bool {
    pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || matches!(bytes[pos - 1], b'-' | b'_'))
}

fn starts_with_ident_ci(s: &str, keyword: &str) -> bool {
    if s.len() < keyword.len() || !s.is_char_boundary(keyword.len()) {
        return false;
    }
    if !s[..keyword.len()].eq_ignore_ascii_case(keyword) {
        return false;
    }
    let next = s.as_bytes().get(keyword.len()).copied();
    !next.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn starts_with_func_ci(s: &str, func: &str) -> bool {
    let needed = func.len() + 1;
    s.len() >= needed
        && s.is_char_boundary(needed)
        && s[..func.len()].eq_ignore_ascii_case(func)
        && s.as_bytes()[func.len()] == b'('
}

fn unquote_css_string(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn escape_css_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
