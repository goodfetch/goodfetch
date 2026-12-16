//! Stable numbered Markdown reference links (`#4864`, `#4866`): rewrites inline
//! Markdown links `[text](dest "title")` into `[text][n]` with a deterministic
//! reference list `[n]: dest "title"` appended at the bottom, skipping fenced
//! code blocks, inline code spans, and image links `![alt](src)`.
//!
//! Link numbering is strictly separate from passage identity: canonical passage
//! byte offsets are taken before this transform runs.

use std::collections::HashMap;

/// Converts inline Markdown links in `markdown` to stable 1-based reference
/// links (`[label][1]`) with a reference definition list appended at the end.
/// Identical `(destination, title)` pairs share one stable number in order of
/// first appearance. Returns `markdown` unchanged when it contains no inline
/// links.
#[must_use]
pub fn number_markdown_links(markdown: &str) -> String {
    if markdown.is_empty() || !markdown.contains("](") {
        return markdown.to_owned();
    }

    let mut refs: Vec<String> = Vec::new();
    let mut ref_index: HashMap<String, usize> = HashMap::new();
    let mut out = String::with_capacity(markdown.len() + 64);

    let mut active_fence: Option<(char, usize)> = None;
    let mut pos = 0usize;
    let bytes = markdown.as_bytes();

    while pos < bytes.len() {
        let line_end = match markdown[pos..].find('\n') {
            Some(rel) => pos + rel + 1,
            None => bytes.len(),
        };
        let line = &markdown[pos..line_end];
        let line_no_nl = line.strip_suffix('\n').unwrap_or(line);

        if let Some((fence_char, fence_len)) = active_fence {
            out.push_str(line);
            if is_closing_fence(line_no_nl, fence_char, fence_len) {
                active_fence = None;
            }
            pos = line_end;
            continue;
        }

        if let Some(fence) = opening_fence(line_no_nl) {
            active_fence = Some(fence);
            out.push_str(line);
            pos = line_end;
            continue;
        }

        rewrite_line(line, &mut out, &mut refs, &mut ref_index);
        pos = line_end;
    }

    if refs.is_empty() {
        return markdown.to_owned();
    }

    let trimmed_end = out.trim_end_matches('\n').len();
    out.truncate(trimmed_end);
    out.push_str("\n\n");
    for (idx, definition) in refs.iter().enumerate() {
        out.push('[');
        out.push_str(&(idx + 1).to_string());
        out.push_str("]: ");
        out.push_str(definition);
        out.push('\n');
    }
    out
}

/// Parses an opening fenced code block line (up to 3 leading spaces, then 3+
/// `` ` `` or `~`, with no backticks in the info string for backtick fences).
fn opening_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = strip_up_to_three_spaces(line);
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    if first == '`' && rest.contains('`') {
        return None;
    }
    Some((first, count))
}

/// Whether `line` closes an active fenced code block of `(fence_char, fence_len)`.
fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let trimmed = strip_up_to_three_spaces(line);
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= fence_len && trimmed[count..].chars().all(|c| c == ' ' || c == '\t')
}

fn strip_up_to_three_spaces(line: &str) -> &str {
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    &line[spaces..]
}

/// Rewrites inline links on one non-fenced Markdown line, skipping inline code
/// spans and image links `![alt](src)`.
fn rewrite_line(
    line: &str,
    out: &mut String,
    refs: &mut Vec<String>,
    ref_index: &mut HashMap<String, usize>,
) {
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Backslash escape: copy both bytes verbatim.
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next_char_len = line[i + 1..].chars().next().map_or(0, char::len_utf8);
            out.push_str(&line[i..i + 1 + next_char_len]);
            i += 1 + next_char_len;
            continue;
        }

        // Inline code span: copy verbatim until matching backtick run.
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close_end) = find_closing_backticks(line, i + tick_len, tick_len) {
                out.push_str(&line[i..close_end]);
                i = close_end;
                continue;
            }
            out.push_str(&line[i..i + tick_len]);
            i += tick_len;
            continue;
        }

        // Image `![alt](src)`: keep intact and advance past `!` + `[...](...)`.
        if bytes[i] == b'!'
            && bytes.get(i + 1) == Some(&b'[')
            && let Some((_, _, total_end)) = parse_inline_link(line, i + 1)
        {
            out.push_str(&line[i..total_end]);
            i = total_end;
            continue;
        }

        // Inline link `[label](dest)` or `[label](dest "title")`.
        if bytes[i] == b'['
            && let Some((label, dest_and_title, total_end)) = parse_inline_link(line, i)
        {
            let def = dest_and_title.trim();
            let number = if let Some(&existing) = ref_index.get(def) {
                existing
            } else {
                let next = refs.len() + 1;
                refs.push(def.to_owned());
                ref_index.insert(def.to_owned(), next);
                next
            };
            out.push('[');
            out.push_str(label);
            out.push_str("][");
            out.push_str(&number.to_string());
            out.push(']');
            i = total_end;
            continue;
        }

        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&line[i..i + ch_len]);
        i += ch_len;
    }
}

fn find_closing_backticks(line: &str, start: usize, tick_len: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return Some(j + run);
            }
            j += run;
        } else {
            j += 1;
        }
    }
    None
}

/// Parses `[label](destination)` starting at `start` (where `line.as_bytes()[start] == b'['`).
/// Returns `(label, inside_parens, end_index_after_close_paren)`.
fn parse_inline_link(line: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = line.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(end) = find_closing_backticks(line, i + tick_len, tick_len) {
                i = end;
                continue;
            }
            i += tick_len;
            continue;
        }
        match bytes[i] {
            b'[' => bracket_depth += 1,
            b']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if bracket_depth != 0 || bytes.get(i + 1) != Some(&b'(') {
        return None;
    }
    let label = &line[start + 1..i];
    let dest_start = i + 2;
    let mut j = dest_start;
    let mut paren_depth = 1usize;
    let mut in_angle = false;
    let mut in_quotes = false;
    while j < bytes.len() {
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if in_quotes {
            if bytes[j] == b'"' {
                in_quotes = false;
            }
            j += 1;
            continue;
        }
        if in_angle {
            if bytes[j] == b'>' {
                in_angle = false;
            }
            j += 1;
            continue;
        }
        match bytes[j] {
            b'<' if j == dest_start => in_angle = true,
            b'"' => in_quotes = true,
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    let dest = &line[dest_start..j];
                    if dest.trim().is_empty() {
                        return None;
                    }
                    return Some((label, dest, j + 1));
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}
