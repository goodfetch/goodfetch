//! Stable numbered Markdown reference links (`#4864`, `#4866`): rewrites inline
//! Markdown links `[text](dest "title")` into `[text][n]` with a deterministic
//! reference list `[n]: dest "title"` appended at the bottom, skipping fenced
//! code blocks, inline code spans, and image links `![alt](src)`.
//!
//! Link numbering is strictly separate from passage identity: canonical passage
//! byte offsets are taken before this transform runs.

use std::collections::{BTreeSet, HashMap};

use super::{is_closing_fence, opening_fence, strip_line_ending};

/// Shared numbering state so links are numbered consistently across multiple
/// chunks of a selected output without colliding with pre-existing numeric
/// Markdown reference definitions or labels.
#[derive(Clone, Debug)]
pub(crate) struct LinkNumberer {
    ref_index: HashMap<String, usize>,
    reserved: BTreeSet<usize>,
    next_num: usize,
}

impl LinkNumberer {
    /// Initializes a numberer that avoids every numeric reference definition or
    /// reference label already present outside fenced code blocks in `document`.
    pub(crate) fn for_document(document: &str) -> Self {
        Self {
            ref_index: HashMap::new(),
            reserved: collect_reserved_numbers(document),
            next_num: 1,
        }
    }

    fn allocate(&mut self, def: &str) -> usize {
        if let Some(&existing) = self.ref_index.get(def) {
            return existing;
        }
        while self.reserved.contains(&self.next_num) {
            self.next_num = self.next_num.saturating_add(1);
        }
        let allocated = self.next_num;
        self.next_num = self.next_num.saturating_add(1);
        self.ref_index.insert(def.to_owned(), allocated);
        allocated
    }

    /// Rewrites inline links in `markdown` using this numberer's shared map,
    /// appending a reference list containing only the links referenced in
    /// `markdown` in order of first appearance.
    pub(crate) fn number_text(&mut self, markdown: &str) -> String {
        if markdown.is_empty() || !markdown.contains("](") {
            return markdown.to_owned();
        }

        let mut local_refs: Vec<(usize, String)> = Vec::new();
        let mut local_seen: BTreeSet<usize> = BTreeSet::new();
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
            let line_no_nl = strip_line_ending(line);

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

            self.rewrite_line(line, &mut out, &mut local_refs, &mut local_seen);
            pos = line_end;
        }

        if local_refs.is_empty() {
            return markdown.to_owned();
        }

        let trimmed_end = out.trim_end_matches(['\r', '\n']).len();
        out.truncate(trimmed_end);
        out.push_str("\n\n");
        for (number, definition) in &local_refs {
            out.push('[');
            out.push_str(&number.to_string());
            out.push_str("]: ");
            out.push_str(definition);
            out.push('\n');
        }
        out
    }

    /// Rewrites inline links on one non-fenced Markdown line, skipping inline code
    /// spans and image links `![alt](src)`.
    fn rewrite_line(
        &mut self,
        line: &str,
        out: &mut String,
        local_refs: &mut Vec<(usize, String)>,
        local_seen: &mut BTreeSet<usize>,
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
                let number = self.allocate(def);
                if local_seen.insert(number) {
                    local_refs.push((number, def.to_owned()));
                }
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
}

/// Converts inline Markdown links in `markdown` to stable 1-based reference
/// links (`[label][1]`) with a reference definition list appended at the end.
/// Identical `(destination, title)` pairs share one stable number in order of
/// first appearance, skipping any numeric reference IDs already used in
/// `markdown`. Returns `markdown` unchanged when it contains no inline links.
#[must_use]
pub fn number_markdown_links(markdown: &str) -> String {
    if markdown.is_empty() || !markdown.contains("](") {
        return markdown.to_owned();
    }
    LinkNumberer::for_document(markdown).number_text(markdown)
}

/// Scans `markdown` (outside fenced code blocks, backslash escapes, and inline
/// code spans) for any `CommonMark` numeric bracket label `[ <sp|tab>* digits
/// <sp|tab>* ]` that does not form a valid inline link `[digits](dest)` —
/// covering `[1]`, `[2][]`, `[ 1 ]:`, `> [1]:`, `[x][ 1 ]`, `![1]`, and
/// unclosed `[1](...` while leaving valid inline links `[1](url)` unreserved.
fn collect_reserved_numbers(markdown: &str) -> BTreeSet<usize> {
    let mut reserved = BTreeSet::new();
    let mut active_fence: Option<(char, usize)> = None;
    let mut pos = 0usize;
    let bytes = markdown.as_bytes();

    while pos < bytes.len() {
        let line_end = match markdown[pos..].find('\n') {
            Some(rel) => pos + rel + 1,
            None => bytes.len(),
        };
        let line_no_nl = strip_line_ending(&markdown[pos..line_end]);

        if let Some((fc, fl)) = active_fence {
            if is_closing_fence(line_no_nl, fc, fl) {
                active_fence = None;
            }
            pos = line_end;
            continue;
        }
        if let Some(fence) = opening_fence(line_no_nl) {
            active_fence = Some(fence);
            pos = line_end;
            continue;
        }

        let lb = line_no_nl.as_bytes();
        let mut i = 0usize;
        while i < lb.len() {
            if lb[i] == b'\\' && i + 1 < lb.len() {
                let next_len = line_no_nl[i + 1..].chars().next().map_or(1, char::len_utf8);
                i += 1 + next_len;
                continue;
            }
            if lb[i] == b'`' {
                let tick_len = lb[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some(close_end) = find_closing_backticks(line_no_nl, i + tick_len, tick_len)
                {
                    i = close_end;
                } else {
                    i += tick_len;
                }
                continue;
            }
            if lb[i] == b'['
                && let Some((num, close)) = parse_numeric_bracket(line_no_nl, i)
            {
                if lb.get(close + 1) != Some(&b'(') || parse_inline_link(line_no_nl, i).is_none() {
                    reserved.insert(num);
                }
                i = close + 1;
                continue;
            }
            i += 1;
        }

        pos = line_end;
    }

    reserved
}

/// Parses `[ <sp|tab>* <digits> <sp|tab>* ]` starting at `open` (`'['`),
/// returning `(parsed_number, close_bracket_index)` for numbers `>= 1`.
fn parse_numeric_bracket(line: &str, open: usize) -> Option<(usize, usize)> {
    let lb = line.as_bytes();
    let mut j = open + 1;
    while j < lb.len() && matches!(lb[j], b' ' | b'\t') {
        j += 1;
    }
    let d_start = j;
    while j < lb.len() && lb[j].is_ascii_digit() {
        j += 1;
    }
    let d_end = j;
    if d_end == d_start {
        return None;
    }
    while j < lb.len() && matches!(lb[j], b' ' | b'\t') {
        j += 1;
    }
    if lb.get(j) != Some(&b']') {
        return None;
    }
    let num = line[d_start..d_end].parse::<usize>().ok()?;
    (num >= 1).then_some((num, j))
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
    let mut quote_char: Option<u8> = None;
    while j < bytes.len() {
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if let Some(q) = quote_char {
            if bytes[j] == q {
                quote_char = None;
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
            b'<' if bytes[dest_start..j]
                .iter()
                .all(|&b| b == b' ' || b == b'\t') =>
            {
                in_angle = true;
            }
            b'"' | b'\'' if j > dest_start && matches!(bytes[j - 1], b' ' | b'\t') => {
                quote_char = Some(bytes[j]);
            }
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
