//! Stable numbered Markdown reference links (`#4864`, `#4866`): rewrites inline
//! Markdown links `[text](dest "title")` into `[text][n]` with a deterministic
//! reference list `[n]: dest "title"` appended at the bottom, skipping fenced
//! code blocks, inline code spans (including multi-line spans inside a
//! paragraph block), and image links `![alt](src)`.
//!
//! Link numbering is strictly separate from passage identity: canonical passage
//! byte offsets are taken before this transform runs.

use std::collections::{BTreeSet, HashMap};

use super::{is_bare_blockquote_line, parse_atx_heading, strip_line_ending};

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

        for_each_markdown_segment(markdown, |segment, verbatim| {
            if verbatim {
                out.push_str(segment);
            } else {
                self.rewrite_block(segment, &mut out, &mut local_refs, &mut local_seen);
            }
        });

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

    /// Rewrites inline links in one non-fenced paragraph block (or ATX heading),
    /// carrying inline code spans across lines within the block and leaving
    /// image links `![alt](src)` and malformed destinations intact.
    fn rewrite_block(
        &mut self,
        block: &str,
        out: &mut String,
        local_refs: &mut Vec<(usize, String)>,
        local_seen: &mut BTreeSet<usize>,
    ) {
        let bytes = block.as_bytes();
        let mut i = 0usize;

        while i < bytes.len() {
            // CommonMark §2.4 backslash escape: only ASCII punctuation is escapable.
            if bytes[i] == b'\\' && bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
                out.push_str(&block[i..i + 2]);
                i += 2;
                continue;
            }

            // Inline code span: copy verbatim until matching backtick run in this block.
            if bytes[i] == b'`' {
                let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some(close_end) = find_closing_backticks(block, i + tick_len, tick_len) {
                    out.push_str(&block[i..close_end]);
                    i = close_end;
                    continue;
                }
                out.push_str(&block[i..i + tick_len]);
                i += tick_len;
                continue;
            }

            // Valid image `![alt](src)`: keep intact and advance past `!` + `[...](...)`.
            if bytes[i] == b'!'
                && bytes.get(i + 1) == Some(&b'[')
                && let Some((_, _, total_end)) = parse_inline_link(block, i + 1)
            {
                out.push_str(&block[i..total_end]);
                i = total_end;
                continue;
            }

            // Valid inline link `[label](dest)` or `[label](dest "title")`.
            if bytes[i] == b'['
                && let Some((label, dest_and_title, total_end)) = parse_inline_link(block, i)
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

            let ch_len = block[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&block[i..i + ch_len]);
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

#[derive(Clone, Copy)]
struct ActiveFence {
    blockquote_depth: usize,
    min_indent: usize,
    fence_char: char,
    fence_len: usize,
}

fn strip_blockquote_prefixes(mut line: &str) -> (usize, &str) {
    let mut depth = 0usize;
    loop {
        let lead = line.bytes().take(3).take_while(|&b| b == b' ').count();
        let after_spaces = &line[lead..];
        let Some(after_gt) = after_spaces.strip_prefix('>') else {
            break;
        };
        depth += 1;
        line = after_gt
            .strip_prefix(' ')
            .or_else(|| after_gt.strip_prefix('\t'))
            .unwrap_or(after_gt);
    }
    (depth, line)
}

fn strip_n_blockquote_prefixes(mut line: &str, count: usize) -> Option<&str> {
    for _ in 0..count {
        let lead = line.bytes().take(3).take_while(|&b| b == b' ').count();
        let after_gt = line[lead..].strip_prefix('>')?;
        line = after_gt
            .strip_prefix(' ')
            .or_else(|| after_gt.strip_prefix('\t'))
            .unwrap_or(after_gt);
    }
    Some(line)
}

fn leading_indent_columns(line: &str) -> (usize, usize) {
    let mut bytes = 0usize;
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => {
                bytes += 1;
                cols += 1;
            }
            b'\t' => {
                bytes += 1;
                cols += 4 - (cols % 4);
            }
            _ => break,
        }
    }
    (bytes, cols)
}

fn strip_list_marker_prefix(line: &str) -> Option<(usize, &str)> {
    let (lead_bytes, lead_cols) = leading_indent_columns(line);
    let rest = &line[lead_bytes..];
    let bytes = rest.as_bytes();
    let marker_len = if matches!(bytes.first(), Some(b'-' | b'*' | b'+'))
        && matches!(bytes.get(1), Some(b' ' | b'\t'))
    {
        1
    } else {
        let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        if (1..=9).contains(&digits)
            && matches!(bytes.get(digits), Some(b'.' | b')'))
            && matches!(bytes.get(digits + 1), Some(b' ' | b'\t'))
        {
            digits + 1
        } else {
            return None;
        }
    };
    let (after_ws_bytes, after_ws_cols) = leading_indent_columns(&rest[marker_len..]);
    let total_cols = lead_cols + marker_len + after_ws_cols;
    Some((total_cols, &rest[marker_len + after_ws_bytes..]))
}

fn parse_fence_opener(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn opening_fence_in_container(line: &str) -> Option<ActiveFence> {
    let line = strip_line_ending(line);
    let (blockquote_depth, rest) = strip_blockquote_prefixes(line);
    let (min_indent, candidate) = if let Some((cols, after_marker)) = strip_list_marker_prefix(rest)
    {
        (if cols >= 4 { cols } else { 0 }, after_marker)
    } else {
        let (lead_bytes, lead_cols) = leading_indent_columns(rest);
        (
            if lead_cols >= 4 { lead_cols } else { 0 },
            &rest[lead_bytes..],
        )
    };
    let (fence_char, fence_len) = parse_fence_opener(candidate)?;
    Some(ActiveFence {
        blockquote_depth,
        min_indent,
        fence_char,
        fence_len,
    })
}

fn is_closing_fence_in_container(rest: &str, fence: ActiveFence) -> bool {
    let (lead_bytes, lead_cols) = leading_indent_columns(rest);
    if lead_cols > fence.min_indent + 3 {
        return false;
    }
    let trimmed = &rest[lead_bytes..];
    let count = trimmed
        .chars()
        .take_while(|&c| c == fence.fence_char)
        .count();
    count >= fence.fence_len && trimmed[count..].chars().all(|c| c == ' ' || c == '\t')
}

/// Partitions `markdown` into contiguous segments, invoking `on_segment(slice, verbatim)`.
/// Fenced code blocks (including fences nested inside blockquotes and ordered/unordered
/// lists), blank lines, and bare blockquote separators are yielded with `verbatim = true`;
/// ATX headings and non-fenced paragraph blocks are yielded with `verbatim = false` so
/// inline code spans carry across wrapped lines without crossing block boundaries
/// (`CommonMark` §6.1).
fn for_each_markdown_segment(markdown: &str, mut on_segment: impl FnMut(&str, bool)) {
    let mut active_fence: Option<ActiveFence> = None;
    let mut block_start: Option<usize> = None;
    let mut pos = 0usize;
    let len = markdown.len();

    while pos < len {
        let line_end = match markdown[pos..].find('\n') {
            Some(rel) => pos + rel + 1,
            None => len,
        };
        let line = &markdown[pos..line_end];
        let line_no_nl = strip_line_ending(line);

        if let Some(fence) = active_fence {
            if let Some(rest) = strip_n_blockquote_prefixes(line_no_nl, fence.blockquote_depth) {
                let stays_in_container = rest.trim().is_empty()
                    || fence.min_indent < 4
                    || leading_indent_columns(rest).1 >= fence.min_indent;
                if stays_in_container {
                    on_segment(line, true);
                    if is_closing_fence_in_container(rest, fence) {
                        active_fence = None;
                    }
                    pos = line_end;
                    continue;
                }
            }
            active_fence = None;
        }

        if let Some(fence) = opening_fence_in_container(line_no_nl) {
            if let Some(bs) = block_start.take() {
                on_segment(&markdown[bs..pos], false);
            }
            active_fence = Some(fence);
            on_segment(line, true);
            pos = line_end;
            continue;
        }

        if line_no_nl.trim().is_empty() || is_bare_blockquote_line(line_no_nl) {
            if let Some(bs) = block_start.take() {
                on_segment(&markdown[bs..pos], false);
            }
            on_segment(line, true);
            pos = line_end;
            continue;
        }

        if parse_atx_heading(line_no_nl).is_some() {
            if let Some(bs) = block_start.take() {
                on_segment(&markdown[bs..pos], false);
            }
            on_segment(line, false);
            pos = line_end;
            continue;
        }

        block_start.get_or_insert(pos);
        pos = line_end;
    }

    if let Some(bs) = block_start {
        on_segment(&markdown[bs..], false);
    }
}

/// Scans `markdown` (outside fenced code blocks, backslash escapes, and inline
/// code spans) for any `CommonMark` numeric bracket label `[ <ws>* digits <ws>* ]`
/// (including multi-line `[\n1]:` definitions) that does not form a valid
/// `CommonMark` §6.3 inline link or image `[digits](dest)` — covering `[1]`,
/// `[2][]`, `[ 1 ]:`, `> [1]:`, `[x][ 1 ]`, `![1]`, `![1](foo bar)`, and
/// unclosed `[1](...` while leaving valid inline `[1](url)` unreserved.
fn collect_reserved_numbers(markdown: &str) -> BTreeSet<usize> {
    let mut reserved = BTreeSet::new();

    for_each_markdown_segment(markdown, |block, verbatim| {
        if verbatim {
            return;
        }
        let lb = block.as_bytes();
        let mut i = 0usize;
        while i < lb.len() {
            if lb[i] == b'\\' && lb.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
                i += 2;
                continue;
            }
            if lb[i] == b'`' {
                let tick_len = lb[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some(close_end) = find_closing_backticks(block, i + tick_len, tick_len) {
                    i = close_end;
                } else {
                    i += tick_len;
                }
                continue;
            }
            if lb[i] == b'['
                && let Some((num, close)) = parse_numeric_bracket(block, i)
            {
                if lb.get(close + 1) != Some(&b'(') || parse_inline_link(block, i).is_none() {
                    reserved.insert(num);
                }
                i = close + 1;
                continue;
            }
            i += 1;
        }
    });

    reserved
}

/// Skips spaces, tabs, and line endings (plus optional blockquote `>` markers
/// on continuation lines) inside a `CommonMark` §4.7 link label.
fn skip_label_ws(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        match bytes[j] {
            b' ' | b'\t' => j += 1,
            b'\r' | b'\n' => {
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'>') {
                    j += 1;
                }
            }
            _ => break,
        }
    }
    j
}

/// Parses `[ <ws>* <digits> <ws>* ]` starting at `open` (`'['`), allowing
/// `CommonMark` §4.7 line breaks inside the label and returning
/// `(parsed_number, close_bracket_index)` for numbers `>= 1`.
fn parse_numeric_bracket(block: &str, open: usize) -> Option<(usize, usize)> {
    let lb = block.as_bytes();
    let d_start = skip_label_ws(lb, open + 1);
    let mut j = d_start;
    while j < lb.len() && lb[j].is_ascii_digit() {
        j += 1;
    }
    let d_end = j;
    if d_end == d_start {
        return None;
    }
    let close = skip_label_ws(lb, d_end);
    if lb.get(close) != Some(&b']') {
        return None;
    }
    let num = block[d_start..d_end].parse::<usize>().ok()?;
    (num >= 1).then_some((num, close))
}

fn find_closing_backticks(block: &str, start: usize, tick_len: usize) -> Option<usize> {
    let bytes = block.as_bytes();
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

/// Parses a `CommonMark` §6.3 inline link `[label](destination [title])`
/// starting at `start` (where `block.as_bytes()[start] == b'['`).
/// Enforces §6.3 destination and title rules:
/// - rejects empty destinations and `\r`/`\n` inside `(...)`;
/// - angle destinations `<...>` forbid unescaped `<`, `\r`, `\n`, and empty `<>`;
/// - bare destinations forbid unescaped spaces and ASCII control characters
///   and require balanced unescaped parentheses;
/// - optional title (`"..."`, `'...'`, or `(...)`) requires preceding
///   whitespace and only spaces/tabs may appear before the closing `)`.
fn parse_inline_link(block: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = block.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(end) = find_closing_backticks(block, i + tick_len, tick_len) {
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

    let label = &block[start + 1..i];
    let dest_start = i + 2;
    let mut j = skip_spaces_tabs(bytes, dest_start);
    if j >= bytes.len() || bytes[j] == b')' {
        return None;
    }

    // Parse destination: either `<...>` or bare destination.
    j = if bytes[j] == b'<' {
        parse_angle_destination(bytes, j)?
    } else {
        parse_bare_destination(bytes, j)?
    };

    let ws_start = j;
    j = skip_spaces_tabs(bytes, j);
    let had_ws = j > ws_start;
    if j >= bytes.len() {
        return None;
    }

    // Optional link title (`"..."`, `'...'`, or `(...)`) after whitespace.
    if bytes[j] != b')' {
        if !had_ws {
            return None;
        }
        j = parse_link_title(bytes, j)?;
        j = skip_spaces_tabs(bytes, j);
    }

    if bytes.get(j) != Some(&b')') {
        return None;
    }
    let inside = &block[dest_start..j];
    if inside.trim().is_empty() {
        return None;
    }
    Some((label, inside, j + 1))
}

fn skip_spaces_tabs(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    j
}

fn parse_angle_destination(bytes: &[u8], open: usize) -> Option<usize> {
    let mut j = open + 1;
    let inner_start = j;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' if bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) => {
                j += 2;
            }
            b'<' | b'\r' | b'\n' => return None,
            b'>' => {
                if j == inner_start {
                    return None;
                }
                return Some(j + 1);
            }
            _ => j += 1,
        }
    }
    None
}

fn parse_bare_destination(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    let mut paren_depth = 0usize;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\\' && bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
            j += 2;
            continue;
        }
        match b {
            b'(' => paren_depth += 1,
            b')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            b' ' | b'\t' => break,
            0x00..=0x1F | 0x7F => return None,
            _ => {}
        }
        j += 1;
    }
    if j == start || paren_depth != 0 {
        return None;
    }
    Some(j)
}

fn parse_link_title(bytes: &[u8], start: usize) -> Option<usize> {
    let open = *bytes.get(start)?;
    let (close, forbid_open) = match open {
        b'"' => (b'"', None),
        b'\'' => (b'\'', None),
        b'(' => (b')', Some(b'(')),
        _ => return None,
    };
    let mut j = start + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\\' && bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
            j += 2;
            continue;
        }
        if b == b'\r' || b == b'\n' {
            if b == b'\r' && bytes.get(j + 1) == Some(&b'\n') {
                j += 2;
            } else {
                j += 1;
            }
            // CommonMark §6.3: link titles may contain single line breaks,
            // never a blank line.
            let mut k = j;
            while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                k += 1;
            }
            if k >= bytes.len() || matches!(bytes[k], b'\r' | b'\n') {
                return None;
            }
            continue;
        }
        if forbid_open == Some(b) {
            return None;
        }
        if b == close {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}
