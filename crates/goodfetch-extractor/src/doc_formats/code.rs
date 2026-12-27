//! Preserve indentation when normalizing line endings. Source files and
//! EPUB chapters share the same Markdown fence rules (#4859).

/// Normalizes `\r\n` and lone `\r` line endings to `\n` in a single `O(N)`
/// pass while preserving every leading space, tab, indentation, and blank line.
pub(crate) fn normalize_line_endings(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_owned();
    }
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

/// A closing fence needs at least as many backticks as the opening fence
/// (`CommonMark` §4.5). Embedded examples must stay inside the block.
fn min_safe_backtick_fence(content: &str) -> usize {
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

pub(crate) const fn is_language_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '+' | '#')
}

pub(crate) fn append_fenced(out: &mut String, content: &str, language: &str) {
    let fence_len = min_safe_backtick_fence(content);
    out.reserve(content.len() + fence_len * 2 + language.len() + 4);
    for _ in 0..fence_len {
        out.push('`');
    }
    out.extend(language.chars().filter(|&ch| is_language_char(ch)));
    out.push('\n');
    out.push_str(content);
    if !content.is_empty() && !content.ends_with('\n') {
        out.push('\n');
    }
    for _ in 0..fence_len {
        out.push('`');
    }
}
