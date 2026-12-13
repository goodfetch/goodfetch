//! Text escaping, whitespace normalization, and block-joining helpers for
//! direct `dom_query` Markdown conversion, matching the CommonMark/GFM rules
//! established in ADR 0007.

use std::borrow::Cow;

#[inline]
pub(super) fn is_document_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' ')
}

#[inline]
pub(super) fn trim_document_whitespace(text: &str) -> &str {
    text.trim_matches(is_document_whitespace)
}

#[inline]
pub(super) fn trim_start_document_whitespace(text: &str) -> &str {
    text.trim_start_matches(is_document_whitespace)
}

#[inline]
pub(super) fn trim_end_document_whitespace(text: &str) -> &str {
    text.trim_end_matches(is_document_whitespace)
}

pub(super) fn strip_leading_whitespace(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim_start();
    let stripped = text.len() - trimmed.len();
    if stripped == 0 {
        (text, None)
    } else {
        (trimmed, Some(&text[..stripped]))
    }
}

pub(super) fn strip_trailing_whitespace(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim_end();
    let stripped = text.len() - trimmed.len();
    if stripped == 0 {
        (text, None)
    } else {
        (trimmed, Some(&text[trimmed.len()..]))
    }
}

pub(super) fn strip_trailing_document_whitespace(text: &str) -> (&str, Option<&str>) {
    let trimmed = trim_end_document_whitespace(text);
    let stripped = text.len() - trimmed.len();
    if stripped == 0 {
        (text, None)
    } else {
        (trimmed, Some(&text[trimmed.len()..]))
    }
}

pub(super) fn trim_newlines(content: &mut String) {
    let start = content.len() - content.trim_start_matches('\n').len();
    if start > 0 {
        content.drain(..start);
    }
    let end = content.trim_end_matches('\n').len();
    content.truncate(end);
}

pub(super) fn trim_output_end_spaces(output: &mut String) {
    let trimmed_len = output.trim_end_matches(' ').len();
    output.truncate(trimmed_len);
}

pub(super) fn trim_output_end(output: &mut String) {
    let trimmed_len = trim_end_document_whitespace(output).len();
    output.truncate(trimmed_len);
}

/// Appends `content` to `output`. In preformatted context it is appended
/// verbatim; otherwise consecutive newlines are capped at two and adjacent
/// spaces between inline pieces are collapsed to one.
pub(super) fn append_normalized_content(output: &mut String, content: &str, is_pre: bool) {
    if content.is_empty() {
        return;
    }
    if output.is_empty() {
        output.push_str(content);
        return;
    }
    if is_pre {
        output.push_str(content);
        return;
    }

    let last_newlines = output.len() - output.trim_end_matches('\n').len();
    let content_newlines = content.len() - content.trim_start_matches('\n').len();
    let total_newlines = last_newlines + content_newlines;

    let mut slice = content;
    if total_newlines > 2 {
        let to_remove = (total_newlines - 2).min(content_newlines);
        slice = &slice[to_remove..];
    }

    if last_newlines == 0
        && content_newlines == 0
        && output.ends_with(' ')
        && slice.starts_with(' ')
    {
        slice = &slice[1..];
    }

    output.push_str(slice);
}

pub(super) fn join_blocks(contents: &[String]) -> String {
    let capacity = contents.iter().map(String::len).sum();
    let mut result = String::with_capacity(capacity);

    for content in contents {
        let content_len = content.len();
        if content_len == 0 {
            continue;
        }

        let result_len = result.len();
        let left = result.trim_end_matches('\n');
        let right = content.trim_start_matches('\n');

        let max_trimmed_newlines = (result_len - left.len()).max(content_len - right.len());
        let separator_newlines = max_trimmed_newlines.min(2);

        result.truncate(left.len());
        if separator_newlines == 1 {
            result.push('\n');
        } else if separator_newlines == 2 {
            result.push_str("\n\n");
        }
        result.push_str(right);
    }
    result
}

pub(super) fn indent_text_except_first_line(
    text: &str,
    indent: usize,
    trim_line_end: bool,
) -> String {
    if indent == 0 {
        return text.to_owned();
    }
    let line_count = text.lines().count();
    let mut result = String::with_capacity(text.len() + line_count.saturating_sub(1) * indent);
    let indent_text = " ".repeat(indent);
    for (idx, line) in text.lines().enumerate() {
        let line = if trim_line_end {
            trim_end_document_whitespace(line)
        } else {
            line
        };
        if idx > 0 {
            result.push('\n');
        }
        if idx > 0 && !line.is_empty() {
            result.push_str(&indent_text);
        }
        result.push_str(line);
    }
    result
}

pub(super) fn is_plain_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return true;
    };

    if matches!(first, b'=' | b'~' | b'>' | b'-' | b'+' | b'#' | b'0'..=b'9') {
        return false;
    }

    let mut previous_was_space = false;
    for &byte in bytes {
        match byte {
            b'\\' | b'*' | b'_' | b'`' | b'[' | b']' | b'<' | b'\t' | b'\n' | b'\r' | 0x0C
            | 0x0B => return false,
            b' ' => {
                if previous_was_space {
                    return false;
                }
                previous_was_space = true;
            }
            _ => previous_was_space = false,
        }
    }

    true
}

pub(super) fn compress_whitespace(input: &str) -> Cow<'_, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }

    let mut result: Option<String> = None;
    let mut in_whitespace = false;

    for (byte_index, ch) in input.char_indices() {
        if ch.is_ascii_whitespace() {
            if in_whitespace {
                if result.is_none() {
                    let mut s = String::with_capacity(input.len());
                    s.push_str(&input[..byte_index]);
                    result = Some(s);
                }
            } else {
                in_whitespace = true;
                if ch == ' ' {
                    if let Some(res) = &mut result {
                        res.push(' ');
                    }
                } else {
                    let res = result.get_or_insert_with(|| {
                        let mut s = String::with_capacity(input.len());
                        s.push_str(&input[..byte_index]);
                        s
                    });
                    res.push(' ');
                }
            }
        } else {
            in_whitespace = false;
            if let Some(res) = &mut result {
                res.push(ch);
            }
        }
    }

    match result {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(input),
    }
}

pub(super) fn escape_if_needed(text: Cow<'_, str>) -> Cow<'_, str> {
    let Some(first) = text.chars().next() else {
        return text;
    };

    let mut need_escape = matches!(first, '=' | '~' | '>' | '-' | '+' | '#' | '0'..='9');
    if !need_escape {
        need_escape = text
            .bytes()
            .any(|b| matches!(b, b'\\' | b'*' | b'_' | b'`' | b'[' | b']'));
    }

    if !need_escape {
        return escape_html(text);
    }

    let needs_leading_backslash = match first {
        '=' | '~' | '>' => true,
        '-' | '+' => text.chars().nth(1) == Some(' '),
        '#' => is_markdown_atx_heading(text.as_ref()),
        _ => false,
    };

    let mut escaped = String::with_capacity(text.len() + 8 + usize::from(needs_leading_backslash));
    if needs_leading_backslash {
        escaped.push('\\');
    }
    for ch in text.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '*' => escaped.push_str("\\*"),
            '_' => escaped.push_str("\\_"),
            '`' => escaped.push_str("\\`"),
            '[' => escaped.push_str("\\["),
            ']' => escaped.push_str("\\]"),
            _ => escaped.push(ch),
        }
    }

    if first.is_ascii_digit()
        && let Some(dot_idx) = index_of_markdown_ordered_item_dot(&escaped)
    {
        escaped.replace_range(dot_idx..=dot_idx, "\\.");
    }

    escape_html(Cow::Owned(escaped))
}

pub(super) fn escape_pre_text_if_needed(text: &str) -> Cow<'_, str> {
    match text.chars().next() {
        Some('`' | '~') => {
            let mut escaped = String::with_capacity(text.len() + 1);
            escaped.push('\\');
            escaped.push_str(text);
            Cow::Owned(escaped)
        }
        _ => Cow::Borrowed(text),
    }
}

fn escape_html(text: Cow<'_, str>) -> Cow<'_, str> {
    let src = text.as_ref();
    if !src.contains('<') {
        return text;
    }

    let mut escaped = String::with_capacity(src.len());
    let mut modified = false;
    let mut last_copy_index = 0;

    for (idx, ch) in src.char_indices() {
        if ch != '<' {
            continue;
        }
        if should_escape_html_like_sequence(&src[idx..]) {
            escaped.push_str(&src[last_copy_index..idx]);
            escaped.push('\\');
            escaped.push('<');
            modified = true;
            last_copy_index = idx + 1;
        }
    }

    if !modified {
        return text;
    }

    escaped.push_str(&src[last_copy_index..]);
    Cow::Owned(escaped)
}

fn should_escape_html_like_sequence(fragment: &str) -> bool {
    let mut chars = fragment.chars();
    let Some('<') = chars.next() else {
        return false;
    };
    let Some(next) = chars.next() else {
        return false;
    };
    match next {
        '!' => {
            let rest = chars.as_str();
            !(rest.starts_with("[CDATA[") || rest.starts_with("\\[CDATA\\["))
        }
        '?' => true,
        '/' => chars.next().is_some_and(|c| c.is_ascii_alphabetic()),
        c if c.is_ascii_alphabetic() => true,
        _ => false,
    }
}

fn is_markdown_atx_heading(text: &str) -> bool {
    let mut is_prev_hash = false;
    for ch in text.chars() {
        if ch == '#' {
            is_prev_hash = true;
        } else if ch == ' ' {
            return is_prev_hash;
        } else {
            return false;
        }
    }
    false
}

fn index_of_markdown_ordered_item_dot(text: &str) -> Option<usize> {
    let mut is_prev_numeric = false;
    let mut dot_byte_offset = 0;
    let mut is_prev_dot = false;
    for (byte_offset, ch) in text.char_indices() {
        if ch.is_numeric() {
            if is_prev_dot {
                return None;
            }
            is_prev_numeric = true;
        } else if ch == '.' {
            if !is_prev_numeric {
                return None;
            }
            dot_byte_offset = byte_offset;
            is_prev_dot = true;
        } else if ch == ' ' {
            return is_prev_dot.then_some(dot_byte_offset);
        } else {
            return None;
        }
    }
    None
}

/// The longest consecutive run of `symbol` in `text`.
pub(super) fn longest_run(text: &str, symbol: char) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for character in text.chars() {
        if character == symbol {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

pub(super) fn inline_code_delimiter(content: &str) -> String {
    let mut run_lengths = Vec::new();
    let mut current_run = 0;
    let mut longest = 0;

    for byte in content.bytes() {
        if byte == b'`' {
            current_run += 1;
            longest = longest.max(current_run);
        } else if current_run > 0 {
            run_lengths.push(current_run);
            current_run = 0;
        }
    }
    if current_run > 0 {
        run_lengths.push(current_run);
    }

    let delimiter_len = if content.starts_with('`') || content.ends_with('`') {
        longest + 1
    } else {
        (1..=longest + 1)
            .find(|length| !run_lengths.contains(length))
            .unwrap_or(longest + 1)
    };

    "`".repeat(delimiter_len)
}

pub(super) fn escape_link_destination(link: &str) -> Cow<'_, str> {
    if !link.contains(['(', ')']) {
        return Cow::Borrowed(link);
    }
    let mut escaped = String::with_capacity(link.len() + 2);
    for ch in link.chars() {
        match ch {
            '(' => escaped.push_str("\\("),
            ')' => escaped.push_str("\\)"),
            _ => escaped.push(ch),
        }
    }
    Cow::Owned(escaped)
}

pub(super) fn process_anchor_title(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut wrote_any = false;
    for line in text.lines() {
        let line = trim_document_whitespace(line);
        if line.is_empty() {
            continue;
        }
        if wrote_any {
            result.push('\n');
        }
        for ch in line.chars() {
            if ch == '"' {
                result.push('\\');
            }
            result.push(ch);
        }
        wrote_any = true;
    }
    result
}

pub(super) fn decimal_digits(mut num: usize) -> usize {
    if num == 0 {
        return 1;
    }
    let mut count = 0;
    while num > 0 {
        count += 1;
        num /= 10;
    }
    count
}
