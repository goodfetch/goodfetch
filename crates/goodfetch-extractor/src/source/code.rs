//! Line-ending normalization and collision-safe fenced code rendering for
//! source code and plain-text conversion (spec #4755, #4859).

/// Normalizes `\r\n` and lone `\r` line endings to `\n` in a single `O(N)`
/// pass while preserving every leading space, tab, indentation, and blank line.
pub(super) fn normalize_line_endings(input: &str) -> String {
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

/// Computes the shortest backtick fence length (`>= 3`) guaranteed not to
/// collide with any backtick sequence inside `content` (`O(N)`).
///
/// Per `CommonMark` §4.5, a backtick fenced code block of length `L` can only be
/// closed by a line containing at least `L` backticks, so choosing
/// `max(3, max_backtick_run + 1)` ensures embedded ```` ``` ```` or longer
/// backtick/tilde fences inside source files never prematurely close or
/// corrupt surrounding Markdown.
pub(super) fn min_safe_backtick_fence(content: &str) -> usize {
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

/// Wraps `content` in a collision-safe Markdown fenced code block tagged with
/// `language`, preserving exact indentation and trailing/internal blank lines.
pub(super) fn wrap_fenced_code(content: &str, language: &str) -> String {
    let fence_len = min_safe_backtick_fence(content);
    let safe_lang: String = language
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '+' | '#'))
        .collect();
    let mut out = String::with_capacity(content.len() + fence_len * 2 + safe_lang.len() + 4);
    for _ in 0..fence_len {
        out.push('`');
    }
    out.push_str(&safe_lang);
    out.push('\n');
    out.push_str(content);
    if !content.is_empty() && !content.ends_with('\n') {
        out.push('\n');
    }
    for _ in 0..fence_len {
        out.push('`');
    }
    out
}
