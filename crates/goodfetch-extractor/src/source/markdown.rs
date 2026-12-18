//! Strict `O(N)` Markdown heading extractor and fence-aware line scanner
//! (spec #4755, #4859).

use std::collections::BTreeMap;

use super::SourceHeading;
use super::sanitize::{
    RefDefStatus, extract_ref_destination, inspect_reference_definition, is_dangerous_destination,
    sanitize_inline, strip_inline_markdown,
};
use crate::whitespace;

/// Output of scanning and sanitizing a Markdown document in one `O(N)` pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedMarkdown {
    /// Headings extracted in document order (ignoring `#` inside code blocks).
    pub headings: Vec<SourceHeading>,
    /// Sanitized Markdown preserving code fences, indentation, and safe links.
    pub markdown: String,
    /// Clean plain text preserving code block indentation and structure.
    pub text: String,
    /// Frontmatter title or first heading title when present.
    pub title: Option<String>,
    /// Optional frontmatter description when present.
    pub description: Option<String>,
    /// Optional frontmatter language when present.
    pub lang: Option<String>,
    /// Additional frontmatter key-value pairs.
    pub frontmatter_meta: BTreeMap<String, String>,
    /// Number of malicious links, autolinks, reference definitions, or active
    /// HTML elements neutralized.
    pub neutralized_references: usize,
}

#[derive(Clone, Copy, Debug)]
struct OpenFence {
    marker: u8,
    len: usize,
}

/// Parses and sanitizes normalized (`\n`-delimited) Markdown text in strict
/// `O(N)` time, respecting `CommonMark` backtick/tilde fences (including nested
/// longer fences), extracting ATX and Setext headings outside code blocks, and
/// neutralizing dangerous link/image/autolink/reference schemes.
pub(super) fn parse_markdown(normalized: &str) -> ParsedMarkdown {
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut frontmatter_meta = BTreeMap::new();
    let mut fm_title = None;
    let mut fm_description = None;
    let mut fm_lang = None;

    let body_start = parse_yaml_frontmatter(
        &lines,
        &mut fm_title,
        &mut fm_description,
        &mut fm_lang,
        &mut frontmatter_meta,
    );

    let mut state = BodyScanState {
        headings: Vec::new(),
        md_lines: Vec::with_capacity(lines.len()),
        text_lines: Vec::with_capacity(lines.len()),
        open_fence: None,
        neutralized: 0,
    };
    scan_body_lines(&lines, body_start, &mut state);

    let title = fm_title
        .or_else(|| {
            state
                .headings
                .iter()
                .find(|h| h.level == 1)
                .map(|h| h.text.clone())
        })
        .or_else(|| state.headings.first().map(|h| h.text.clone()));

    ParsedMarkdown {
        headings: state.headings,
        markdown: state.md_lines.join("\n"),
        text: state.text_lines.join("\n"),
        title,
        description: fm_description,
        lang: fm_lang,
        frontmatter_meta,
        neutralized_references: state.neutralized,
    }
}

struct BodyScanState {
    headings: Vec<SourceHeading>,
    md_lines: Vec<String>,
    text_lines: Vec<String>,
    open_fence: Option<OpenFence>,
    neutralized: usize,
}

fn scan_body_lines(lines: &[&str], body_start: usize, state: &mut BodyScanState) {
    let mut idx = body_start;
    let mut prev_allows_indented_code = true;
    while idx < lines.len() {
        let line = lines[idx];
        let line_num = idx + 1;

        if let Some(fence) = state.open_fence {
            if is_closing_fence(line, fence) {
                state.open_fence = None;
                prev_allows_indented_code = false;
                state.md_lines.push(line.to_owned());
            } else {
                state.md_lines.push(line.to_owned());
                state.text_lines.push(line.to_owned());
            }
            idx += 1;
            continue;
        }

        if let Some(fence) = parse_opening_fence(line) {
            state.open_fence = Some(fence);
            prev_allows_indented_code = false;
            state.md_lines.push(line.to_owned());
            idx += 1;
            continue;
        }

        if line.trim().is_empty() {
            state.md_lines.push(line.to_owned());
            state.text_lines.push(String::new());
            prev_allows_indented_code = true;
            idx += 1;
            continue;
        }

        if prev_allows_indented_code && is_indented_code_line(line) {
            state.md_lines.push(line.to_owned());
            state.text_lines.push(line.to_owned());
            prev_allows_indented_code = true;
            idx += 1;
            continue;
        }

        if let Some(consumed) = try_consume_reference_definition(lines, idx, state) {
            prev_allows_indented_code = false;
            idx += consumed;
            continue;
        }

        if let Some((level, heading_raw)) = parse_atx_heading(line) {
            let sanitized_heading = sanitize_inline(heading_raw, &mut state.neutralized);
            let clean_text = strip_inline_markdown(&sanitized_heading);
            if !clean_text.is_empty() {
                state.headings.push(SourceHeading {
                    level,
                    text: clean_text.clone(),
                    line: line_num,
                });
            }
            let prefix = "#".repeat(usize::from(level));
            state.md_lines.push(format!("{prefix} {sanitized_heading}"));
            state.text_lines.push(clean_text);
            prev_allows_indented_code = false;
            idx += 1;
            continue;
        }

        if idx + 1 < lines.len()
            && is_setext_candidate(line)
            && let Some(level) = parse_setext_underline(lines[idx + 1])
        {
            let sanitized_line = sanitize_inline(line.trim(), &mut state.neutralized);
            let clean_text = strip_inline_markdown(&sanitized_line);
            if !clean_text.is_empty() {
                state.headings.push(SourceHeading {
                    level,
                    text: clean_text.clone(),
                    line: line_num,
                });
            }
            state.md_lines.push(sanitized_line);
            state.md_lines.push(lines[idx + 1].to_owned());
            state.text_lines.push(clean_text);
            prev_allows_indented_code = false;
            idx += 2;
            continue;
        }

        let sanitized_line = sanitize_inline(line, &mut state.neutralized);
        state
            .text_lines
            .push(strip_inline_markdown(&sanitized_line));
        state.md_lines.push(sanitized_line);
        prev_allows_indented_code = false;
        idx += 1;
    }
}

fn try_consume_reference_definition(
    lines: &[&str],
    idx: usize,
    state: &mut BodyScanState,
) -> Option<usize> {
    let line = lines[idx];
    match inspect_reference_definition(line)? {
        RefDefStatus::Malicious => {
            state.neutralized += 1;
            Some(1)
        }
        RefDefStatus::Safe => {
            state.md_lines.push(line.to_owned());
            Some(1)
        }
        RefDefStatus::NeedsContinuation => {
            let next_line = *lines.get(idx + 1)?;
            let (dest, trailing) = extract_ref_destination(next_line)?;
            if is_dangerous_destination(dest) {
                state.neutralized += 1;
                Some(2)
            } else if !trailing.contains('<') && !trailing.contains("](") {
                state.md_lines.push(line.to_owned());
                state.md_lines.push(next_line.to_owned());
                Some(2)
            } else {
                None
            }
        }
    }
}

fn parse_yaml_frontmatter(
    lines: &[&str],
    title: &mut Option<String>,
    description: &mut Option<String>,
    lang: &mut Option<String>,
    meta: &mut BTreeMap<String, String>,
) -> usize {
    if lines.first().copied().map(str::trim) != Some("---") {
        return 0;
    }
    let Some(end_rel) = lines[1..]
        .iter()
        .position(|line| matches!(line.trim(), "---" | "..."))
    else {
        return 0;
    };
    let end_idx = end_rel + 1;
    if !is_yaml_frontmatter_block(&lines[1..end_idx]) {
        return 0;
    }
    for &line in &lines[1..end_idx] {
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            continue;
        }
        let val = whitespace::collapsed(raw_val.trim().trim_matches(['"', '\'']));
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "title" if title.is_none() => *title = Some(val),
            "description" if description.is_none() => *description = Some(val),
            "lang" | "language" if lang.is_none() => *lang = Some(val),
            _ => {
                meta.entry(key).or_insert(val);
            }
        }
    }
    end_idx + 1
}

fn is_yaml_frontmatter_block(block: &[&str]) -> bool {
    let mut saw_key_value = false;
    for &line in block {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if !saw_key_value {
                return false;
            }
            continue;
        }
        let Some((raw_key, _)) = line.split_once(':') else {
            return false;
        };
        let key = raw_key.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return false;
        }
        saw_key_value = true;
    }
    saw_key_value
}

fn count_leading_spaces(line: &str) -> (usize, &str) {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    (spaces, &line[spaces..])
}

fn is_indented_code_line(line: &str) -> bool {
    line.starts_with('\t') || line.starts_with("    ")
}

fn parse_opening_fence(line: &str) -> Option<OpenFence> {
    let (spaces, rest) = count_leading_spaces(line);
    if spaces > 3 {
        return None;
    }
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &rest[len..];
    if first == b'`' && info.contains('`') {
        return None;
    }
    Some(OpenFence { marker: first, len })
}

fn is_closing_fence(line: &str, open: OpenFence) -> bool {
    let (spaces, rest) = count_leading_spaces(line);
    if spaces > 3 {
        return false;
    }
    let count = rest.bytes().take_while(|&b| b == open.marker).count();
    if count < open.len {
        return false;
    }
    rest[count..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let (spaces, rest) = count_leading_spaces(line);
    if spaces > 3 || !rest.starts_with('#') {
        return None;
    }
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    let mut body = after.trim();
    let without_trailing_hashes = body.trim_end_matches('#');
    if without_trailing_hashes.len() < body.len()
        && (without_trailing_hashes.is_empty() || without_trailing_hashes.ends_with([' ', '\t']))
    {
        body = without_trailing_hashes.trim_end();
    }
    let level = u8::try_from(hashes).ok()?;
    Some((level, body))
}

fn is_setext_candidate(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.starts_with(['>', '#', '-', '*', '+'])
}

fn parse_setext_underline(line: &str) -> Option<u8> {
    let (spaces, rest) = count_leading_spaces(line);
    if spaces > 3 {
        return None;
    }
    let trimmed = rest.trim_end_matches([' ', '\t']);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        return Some(1);
    }
    if trimmed.bytes().all(|b| b == b'-') {
        return Some(2);
    }
    None
}
