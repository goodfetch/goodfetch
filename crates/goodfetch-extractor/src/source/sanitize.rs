//! Strict `O(N)` inline Markdown link, autolink, reference-definition, and
//! active-HTML sanitizer (spec #4755, #4859).

/// Checks if `line` is a Markdown reference link definition `[id]: destination`.
/// Returns `Some(true)` when its destination uses a dangerous URI scheme,
/// `Some(false)` when it is a safe reference definition, and `None` otherwise.
pub(super) fn inspect_reference_definition(line: &str) -> Option<bool> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[spaces..];
    if spaces > 3 || !rest.starts_with('[') {
        return None;
    }
    let close = rest[1..].find("]:")? + 1;
    if close <= 1 {
        return None;
    }
    let after_colon = rest[close + 2..].trim_start();
    if after_colon.is_empty() {
        return Some(false);
    }
    let dest = if let Some(inner) = after_colon.strip_prefix('<') {
        inner.split('>').next().unwrap_or(inner)
    } else {
        after_colon
            .split_ascii_whitespace()
            .next()
            .unwrap_or(after_colon)
    };
    Some(is_dangerous_destination(dest))
}

/// Sanitizes inline Markdown links, images, autolinks, and active HTML tags
/// in one `O(N)` pass while skipping inline code spans verbatim.
pub(super) fn sanitize_inline(line: &str, neutralized: &mut usize) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut idx = 0;

    while idx < bytes.len() {
        // Inline code span: preserve verbatim so code like `` `javascript:void(0)` `` stays intact.
        if bytes[idx] == b'`' {
            let tick_len = bytes[idx..].iter().take_while(|&&b| b == b'`').count();
            if let Some(end_after) = find_closing_backticks(bytes, idx + tick_len, tick_len) {
                out.push_str(&line[idx..end_after]);
                idx = end_after;
                continue;
            }
            out.push_str(&line[idx..idx + tick_len]);
            idx += tick_len;
            continue;
        }

        // Escaped character (`\[`, `\<`, etc.)
        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            let ch = line[idx + 1..].chars().next().unwrap_or(' ');
            out.push('\\');
            out.push(ch);
            idx += 1 + ch.len_utf8();
            continue;
        }

        // Image `![alt](dest)` or link `[label](dest)`
        if (bytes[idx] == b'!' && idx + 1 < bytes.len() && bytes[idx + 1] == b'[')
            || bytes[idx] == b'['
        {
            let is_image = bytes[idx] == b'!';
            let bracket_start = if is_image { idx + 1 } else { idx };
            if let Some((label, dest, end_idx)) = parse_inline_link(line, bracket_start) {
                if is_dangerous_destination(dest) {
                    *neutralized += 1;
                    out.push_str(label);
                } else {
                    out.push_str(&line[idx..end_idx]);
                }
                idx = end_idx;
                continue;
            }
        }

        // Autolink `<scheme:...>` or raw active HTML tag.
        if bytes[idx] == b'<'
            && let Some((true, replacement, end_idx)) = parse_angle_construct(line, idx)
        {
            *neutralized += 1;
            out.push_str(replacement);
            idx = end_idx;
            continue;
        }

        let ch = line[idx..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        idx += ch.len_utf8();
    }

    out
}

/// Converts one sanitized Markdown prose line to clean plain text while
/// leaving inline code content readable and stripping link destinations.
pub(super) fn strip_inline_markdown(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut idx = 0;

    while idx < bytes.len() {
        if bytes[idx] == b'`' {
            let tick_len = bytes[idx..].iter().take_while(|&&b| b == b'`').count();
            if let Some(end_after) = find_closing_backticks(bytes, idx + tick_len, tick_len) {
                out.push_str(&line[idx + tick_len..end_after - tick_len]);
                idx = end_after;
                continue;
            }
            out.push_str(&line[idx..idx + tick_len]);
            idx += tick_len;
            continue;
        }
        if (bytes[idx] == b'!' && idx + 1 < bytes.len() && bytes[idx + 1] == b'[')
            || bytes[idx] == b'['
        {
            let bracket_start = if bytes[idx] == b'!' { idx + 1 } else { idx };
            if let Some((label, _, end_idx)) = parse_inline_link(line, bracket_start) {
                out.push_str(label);
                idx = end_idx;
                continue;
            }
        }
        let ch = line[idx..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        idx += ch.len_utf8();
    }

    out
}

/// Returns `true` when `dest` resolves to a dangerous URI scheme
/// (`javascript:`, `vbscript:`, `data:`, `file:`, `blob:`) even after
/// decoding HTML numeric character references and stripping ASCII whitespace
/// or control bytes.
pub(super) fn is_dangerous_destination(dest: &str) -> bool {
    let unescaped = decode_basic_entities(dest);
    let mut scheme = Vec::with_capacity(16);
    for &b in unescaped.as_bytes() {
        if b <= 0x20 {
            continue;
        }
        if b == b':' {
            return matches!(
                scheme.as_slice(),
                b"javascript" | b"vbscript" | b"data" | b"file" | b"blob"
            );
        }
        if matches!(b, b'/' | b'\\' | b'?' | b'#') {
            return false;
        }
        if scheme.len() >= 16 {
            return false;
        }
        scheme.push(b.to_ascii_lowercase());
    }
    false
}

fn find_closing_backticks(bytes: &[u8], start: usize, tick_len: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return Some(i + run);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn parse_inline_link(line: &str, bracket_start: usize) -> Option<(&str, &str, usize)> {
    let bytes = line.as_bytes();
    let mut i = bracket_start + 1;
    let mut depth = 1_usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'[' {
            depth += 1;
        } else if bytes[i] == b']' {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        i += 1;
    }
    if depth != 0 || i + 1 >= bytes.len() || bytes[i + 1] != b'(' {
        return None;
    }
    let label = &line[bracket_start + 1..i];
    let paren_start = i + 2;
    let (dest, close_paren) = parse_link_destination(line, paren_start)?;
    Some((label, dest, close_paren + 1))
}

fn parse_link_destination(line: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'<' {
        let dest_start = i + 1;
        let rel_end = bytes[dest_start..].iter().position(|&b| b == b'>')?;
        let dest_end = dest_start + rel_end;
        let close_paren = find_closing_paren(bytes, dest_end + 1)?;
        return Some((&line[dest_start..dest_end], close_paren));
    }

    let dest_start = i;
    let mut paren_depth = 0_usize;
    let mut dest_end = dest_start;
    let mut saw_ws = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            if !saw_ws {
                dest_end = i;
            }
            continue;
        }
        if b == b'(' {
            paren_depth += 1;
        } else if b == b')' {
            if paren_depth == 0 {
                return Some((&line[dest_start..dest_end], i));
            }
            paren_depth -= 1;
        } else if b.is_ascii_whitespace() && paren_depth == 0 {
            // Only treat whitespace as separating a link title when the next
            // non-whitespace character actually begins a CommonMark title
            // (`"`, `'`, or `(`); otherwise keep scanning so whitespace-obfuscated
            // schemes such as `java\tscript:alert(1)` remain part of `dest`.
            let next_non_ws = bytes[i..].iter().find(|&&ch| !ch.is_ascii_whitespace());
            if matches!(next_non_ws, Some(b'"' | b'\'' | b'(')) {
                saw_ws = true;
            }
        }
        i += 1;
        if !saw_ws {
            dest_end = i;
        }
    }
    None
}

fn find_closing_paren(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            in_quote = Some(b);
        } else if b == b')' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_angle_construct(line: &str, start: usize) -> Option<(bool, &str, usize)> {
    let rest = &line[start + 1..];
    let rel_end = rest.find('>')?;
    let inner = &rest[..rel_end];
    let end_idx = start + 1 + rel_end + 1;

    if !inner.contains([' ', '\t']) && is_dangerous_destination(inner) {
        return Some((true, "", end_idx));
    }

    let trimmed = inner.trim_start();
    let tag_name: String = trimmed
        .trim_start_matches('/')
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();

    if matches!(tag_name.as_str(), "script" | "iframe" | "object" | "embed") {
        if tag_name == "script" && !trimmed.starts_with('/') {
            let after_open = &line[end_idx..];
            if let Some(close_pos) = find_ascii_ci(after_open, "</script>") {
                return Some((true, "", end_idx + close_pos + "</script>".len()));
            }
        }
        return Some((true, "", end_idx));
    }

    if contains_dangerous_html_attr(inner) {
        return Some((true, "", end_idx));
    }

    None
}

fn contains_dangerous_html_attr(tag_inner: &str) -> bool {
    let lower = tag_inner.to_ascii_lowercase();
    for attr in ["href=", "src=", "xlink:href=", "formaction="] {
        if let Some(pos) = lower.find(attr) {
            let value_part = tag_inner[pos + attr.len()..].trim_start();
            let raw_val = if let Some(stripped) = value_part.strip_prefix('"') {
                stripped.split('"').next().unwrap_or(stripped)
            } else if let Some(stripped) = value_part.strip_prefix('\'') {
                stripped.split('\'').next().unwrap_or(stripped)
            } else {
                value_part
                    .split_ascii_whitespace()
                    .next()
                    .unwrap_or(value_part)
            };
            if is_dangerous_destination(raw_val) {
                return true;
            }
        }
    }
    false
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

fn decode_basic_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some(rel) = bytes[i + 1..].iter().position(|&b| b == b';')
            && rel <= 10
        {
            let entity = &input[i + 1..i + 1 + rel];
            if let Some(ch) = decode_char_entity(entity) {
                out.push(ch);
                i += rel + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_char_entity(entity: &str) -> Option<char> {
    if let Some(body) = entity.strip_prefix('#') {
        let code = if let Some(hex) = body.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            body.parse::<u32>().ok()?
        };
        return char::from_u32(code);
    }
    match entity {
        "colon" => Some(':'),
        "tab" => Some('\t'),
        "newline" => Some('\n'),
        _ => None,
    }
}
