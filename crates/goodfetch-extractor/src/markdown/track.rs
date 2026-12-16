//! Zero-cost in-renderer byte-offset tracking for canonical Markdown
//! extraction (`#4757` / `#4864`): [`NoTrack`] is a zero-sized sink that
//! compiles away completely for plain `{ markdown: true }`, while [`SpanTrack`]
//! records exact UTF-8 byte spans, pre-order DOM indices, and page numbers
//! directly as Markdown is emitted—eliminating post-hoc string alignment.

use std::borrow::Cow;

use dom_query::NodeRef;
use goodfetch_protocol::page::{RangeUnit, UnavailableRange};

use super::text::{
    append_normalized_content, escape_if_needed, escape_pre_text_if_needed,
    trim_end_document_whitespace,
};
use crate::passages::{
    CanonicalExtraction, DomMarkerMap, NodeMeta, PageByteSpan, TextSplit, UnavailableMark,
};

/// One contiguous UTF-8 byte span in rendered Markdown mapped to its source
/// DOM node's pre-order index and optional 1-based page number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EmittedSpan {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) ord: u32,
    pub(super) page: Option<u32>,
}

/// Sink parameterized on the Markdown renderer so plain Markdown (`NoTrack`)
/// pays zero allocation or branching cost while tracked canonical extraction
/// (`SpanTrack`) records exact byte offsets for every emitted node.
pub(super) trait TrackSink {
    type Buf: Default;

    fn is_tracked(&self) -> bool;

    #[inline]
    fn new_buf(&self) -> Self::Buf {
        Self::Buf::default()
    }

    fn resolve_meta(&self, node: NodeRef<'_>, inherited: Option<NodeMeta>) -> Option<NodeMeta>;

    fn node_splits(&self, node: NodeRef<'_>) -> Option<&[TextSplit]>;

    fn push_span(&self, buf: &mut Self::Buf, start: usize, end: usize, meta: Option<NodeMeta>);

    fn append_shifted(
        &self,
        dst: &mut Self::Buf,
        src: &Self::Buf,
        trim_start: usize,
        trim_end: usize,
        offset: usize,
    );

    fn truncate(&self, buf: &mut Self::Buf, new_len: usize);

    fn trim_range(&self, buf: &mut Self::Buf, start: usize, end: usize);

    fn max_ord(&self, buf: &Self::Buf, fallback: Option<NodeMeta>) -> Option<NodeMeta>;

    fn remap_heading(
        &self,
        node_meta: Option<NodeMeta>,
        level: u8,
        content: &str,
        src: &Self::Buf,
        dst: &mut Self::Buf,
    );

    fn remap_indented(
        &self,
        src: &Self::Buf,
        text: &str,
        indent: usize,
        trim_line_end: bool,
        first_line_offset: usize,
        dst: &mut Self::Buf,
    );

    fn remap_blockquote(
        &self,
        src: &Self::Buf,
        content: &str,
        prefix_offset: usize,
        dst: &mut Self::Buf,
    );

    fn remap_table_cell(&self, src: &Self::Buf, raw_content: &str) -> (String, Self::Buf);

    #[expect(
        clippy::too_many_arguments,
        reason = "internal tracked text emitter mirroring write_text parameters"
    )]
    fn write_text_segments(
        &self,
        raw: &str,
        segments: &[(usize, Option<NodeMeta>)],
        output: &mut String,
        buf: &mut Self::Buf,
        is_pre: bool,
        parent_is_pre: bool,
        trim_leading_spaces: bool,
    );
}

/// Zero-sized no-op sink used by plain `markdown(nodes)`.
#[derive(Clone, Copy, Default)]
pub(super) struct NoTrack;

impl TrackSink for NoTrack {
    type Buf = ();

    #[inline]
    fn is_tracked(&self) -> bool {
        false
    }

    #[inline]
    fn resolve_meta(&self, _node: NodeRef<'_>, _inherited: Option<NodeMeta>) -> Option<NodeMeta> {
        None
    }

    #[inline]
    fn node_splits(&self, _node: NodeRef<'_>) -> Option<&[TextSplit]> {
        None
    }

    #[inline]
    fn push_span(&self, _buf: &mut (), _start: usize, _end: usize, _meta: Option<NodeMeta>) {}

    #[inline]
    fn append_shifted(
        &self,
        _dst: &mut (),
        _src: &(),
        _trim_start: usize,
        _trim_end: usize,
        _offset: usize,
    ) {
    }

    #[inline]
    fn truncate(&self, _buf: &mut (), _new_len: usize) {}

    #[inline]
    fn trim_range(&self, _buf: &mut (), _start: usize, _end: usize) {}

    #[inline]
    fn max_ord(&self, _buf: &(), _fallback: Option<NodeMeta>) -> Option<NodeMeta> {
        None
    }

    #[inline]
    fn remap_heading(
        &self,
        _node_meta: Option<NodeMeta>,
        _level: u8,
        _content: &str,
        _src: &(),
        _dst: &mut (),
    ) {
    }

    #[inline]
    fn remap_indented(
        &self,
        _src: &(),
        _text: &str,
        _indent: usize,
        _trim_line_end: bool,
        _first_line_offset: usize,
        _dst: &mut (),
    ) {
    }

    #[inline]
    fn remap_blockquote(&self, _src: &(), _content: &str, _prefix_offset: usize, _dst: &mut ()) {}

    #[inline]
    fn remap_table_cell(&self, _src: &(), raw_content: &str) -> (String, ()) {
        let cell = raw_content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace('|', "\\|");
        (cell, ())
    }

    #[inline]
    fn write_text_segments(
        &self,
        _raw: &str,
        _segments: &[(usize, Option<NodeMeta>)],
        _output: &mut String,
        _buf: &mut (),
        _is_pre: bool,
        _parent_is_pre: bool,
        _trim_leading_spaces: bool,
    ) {
    }
}

/// Active sink collecting [`EmittedSpan`]s against a [`DomMarkerMap`].
pub(super) struct SpanTrack<'m> {
    markers: &'m DomMarkerMap,
}

impl<'m> SpanTrack<'m> {
    pub(super) const fn new(markers: &'m DomMarkerMap) -> Self {
        Self { markers }
    }
}

impl TrackSink for SpanTrack<'_> {
    type Buf = Vec<EmittedSpan>;

    #[inline]
    fn is_tracked(&self) -> bool {
        true
    }

    fn resolve_meta(&self, node: NodeRef<'_>, inherited: Option<NodeMeta>) -> Option<NodeMeta> {
        if let Some(&meta) = self.markers.nodes.get(&node.id) {
            return Some(meta);
        }
        if inherited.is_some() {
            return inherited;
        }
        let mut cur = node.parent();
        while let Some(parent) = cur {
            if let Some(&meta) = self.markers.nodes.get(&parent.id) {
                return Some(meta);
            }
            cur = parent.parent();
        }
        None
    }

    fn node_splits(&self, node: NodeRef<'_>) -> Option<&[TextSplit]> {
        self.markers.splits.get(&node.id).map(Vec::as_slice)
    }

    fn push_span(
        &self,
        buf: &mut Vec<EmittedSpan>,
        start: usize,
        end: usize,
        meta: Option<NodeMeta>,
    ) {
        push_span_vec(buf, start, end, meta);
    }

    fn append_shifted(
        &self,
        dst: &mut Vec<EmittedSpan>,
        src: &Vec<EmittedSpan>,
        trim_start: usize,
        trim_end: usize,
        offset: usize,
    ) {
        append_shifted_vec(dst, src, trim_start, trim_end, offset);
    }

    fn truncate(&self, buf: &mut Vec<EmittedSpan>, new_len: usize) {
        truncate_spans(buf, new_len);
    }

    fn trim_range(&self, buf: &mut Vec<EmittedSpan>, start: usize, end: usize) {
        let mut out = Vec::with_capacity(buf.len());
        append_shifted_vec(&mut out, buf, start, end, 0);
        *buf = out;
    }

    fn max_ord(&self, buf: &Vec<EmittedSpan>, fallback: Option<NodeMeta>) -> Option<NodeMeta> {
        let max_span_ord = buf.iter().map(|s| s.ord).max();
        match (fallback, max_span_ord) {
            (Some(meta), Some(ord)) => Some(NodeMeta {
                ord: meta.ord.max(ord),
                page: meta.page,
            }),
            (Some(meta), None) => Some(meta),
            (None, Some(_)) => buf.last().map(|s| NodeMeta {
                ord: s.ord,
                page: s.page,
            }),
            (None, None) => None,
        }
    }

    fn remap_heading(
        &self,
        node_meta: Option<NodeMeta>,
        level: u8,
        content: &str,
        src: &Vec<EmittedSpan>,
        dst: &mut Vec<EmittedSpan>,
    ) {
        let mut out_pos = 2usize;
        if content.is_empty() {
            push_span_vec(dst, out_pos, out_pos + usize::from(level), node_meta);
            return;
        }
        let prefix_len = usize::from(level) + 1;
        for (idx, (line_start, raw_line)) in lines_with_offsets(content).into_iter().enumerate() {
            let trimmed = raw_line.trim_end();
            if idx == 0 {
                if trimmed.is_empty() {
                    let hash_len = usize::from(level);
                    push_span_vec(dst, out_pos, out_pos + hash_len, node_meta);
                    out_pos += hash_len;
                } else {
                    push_span_vec(dst, out_pos, out_pos + prefix_len, node_meta);
                    out_pos += prefix_len;
                    append_shifted_vec(dst, src, line_start, line_start + trimmed.len(), out_pos);
                    out_pos += trimmed.len();
                }
            } else {
                out_pos += 1;
                append_shifted_vec(dst, src, line_start, line_start + trimmed.len(), out_pos);
                out_pos += trimmed.len();
            }
        }
    }

    fn remap_indented(
        &self,
        src: &Vec<EmittedSpan>,
        text: &str,
        indent: usize,
        trim_line_end: bool,
        first_line_offset: usize,
        dst: &mut Vec<EmittedSpan>,
    ) {
        if indent == 0 {
            append_shifted_vec(dst, src, 0, text.len(), first_line_offset);
            return;
        }
        let mut out_pos = first_line_offset;
        for (idx, (line_start, raw_line)) in lines_with_offsets(text).into_iter().enumerate() {
            let line = if trim_line_end {
                trim_end_document_whitespace(raw_line)
            } else {
                raw_line
            };
            let line_end = line_start + line.len();
            if idx > 0 {
                out_pos += 1;
            }
            if idx > 0 && !line.is_empty() {
                if let Some(meta) = first_span_in(src, line_start, line_end) {
                    push_span_vec(dst, out_pos, out_pos + indent, Some(meta));
                }
                out_pos += indent;
            }
            append_shifted_vec(dst, src, line_start, line_end, out_pos);
            out_pos += line.len();
        }
    }

    fn remap_blockquote(
        &self,
        src: &Vec<EmittedSpan>,
        content: &str,
        prefix_offset: usize,
        dst: &mut Vec<EmittedSpan>,
    ) {
        let mut out_pos = prefix_offset;
        for (idx, (line_start, line)) in lines_with_offsets(content).into_iter().enumerate() {
            if idx > 0 {
                out_pos += 1;
            }
            let line_end = line_start + line.len();
            if !line.is_empty()
                && let Some(meta) = first_span_in(src, line_start, line_end)
            {
                push_span_vec(dst, out_pos, out_pos + 2, Some(meta));
            }
            out_pos += 2;
            append_shifted_vec(dst, src, line_start, line_end, out_pos);
            out_pos += line.len();
        }
    }

    fn remap_table_cell(
        &self,
        src: &Vec<EmittedSpan>,
        raw_content: &str,
    ) -> (String, Vec<EmittedSpan>) {
        let mut out = String::with_capacity(raw_content.len());
        let mut spans = Vec::new();
        let mut span_idx = 0usize;
        let mut in_word = false;
        let mut wrote_word = false;

        for (byte_idx, ch) in raw_content.char_indices() {
            if ch.is_whitespace() {
                in_word = false;
                continue;
            }
            if !in_word {
                if wrote_word {
                    out.push(' ');
                }
                in_word = true;
                wrote_word = true;
            }
            while span_idx < src.len() && src[span_idx].end <= byte_idx {
                span_idx += 1;
            }
            let meta = src.get(span_idx).and_then(|s| {
                (byte_idx >= s.start && byte_idx < s.end).then_some(NodeMeta {
                    ord: s.ord,
                    page: s.page,
                })
            });
            let out_start = out.len();
            if ch == '|' {
                out.push_str("\\|");
            } else {
                out.push(ch);
            }
            let out_end = out.len();
            push_span_vec(&mut spans, out_start, out_end, meta);
        }
        (out, spans)
    }

    fn write_text_segments(
        &self,
        raw: &str,
        segments: &[(usize, Option<NodeMeta>)],
        output: &mut String,
        buf: &mut Vec<EmittedSpan>,
        is_pre: bool,
        parent_is_pre: bool,
        trim_leading_spaces: bool,
    ) {
        write_text_tracked(
            raw,
            segments,
            output,
            buf,
            is_pre,
            parent_is_pre,
            trim_leading_spaces,
        );
    }
}

fn push_span_vec(buf: &mut Vec<EmittedSpan>, start: usize, end: usize, meta: Option<NodeMeta>) {
    if start >= end {
        return;
    }
    let Some(meta) = meta else {
        return;
    };
    if let Some(last) = buf.last_mut()
        && last.end == start
        && last.ord == meta.ord
        && last.page == meta.page
    {
        last.end = end;
        return;
    }
    buf.push(EmittedSpan {
        start,
        end,
        ord: meta.ord,
        page: meta.page,
    });
}

fn append_shifted_vec(
    dst: &mut Vec<EmittedSpan>,
    src: &[EmittedSpan],
    trim_start: usize,
    trim_end: usize,
    offset: usize,
) {
    if trim_start >= trim_end {
        return;
    }
    for span in src {
        let s = span.start.max(trim_start);
        let e = span.end.min(trim_end);
        if s < e {
            push_span_vec(
                dst,
                offset + (s - trim_start),
                offset + (e - trim_start),
                Some(NodeMeta {
                    ord: span.ord,
                    page: span.page,
                }),
            );
        }
    }
}

fn truncate_spans(buf: &mut Vec<EmittedSpan>, new_len: usize) {
    while let Some(last) = buf.last_mut() {
        if last.start >= new_len {
            buf.pop();
        } else {
            if last.end > new_len {
                last.end = new_len;
            }
            break;
        }
    }
}

fn first_span_in(src: &[EmittedSpan], start: usize, end: usize) -> Option<NodeMeta> {
    src.iter()
        .find(|s| s.start < end && s.end > start)
        .map(|s| NodeMeta {
            ord: s.ord,
            page: s.page,
        })
}

fn lines_with_offsets(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < text.len() {
        let (raw_end, next_pos) = match text[pos..].find('\n') {
            Some(rel) => (pos + rel, pos + rel + 1),
            None => (text.len(), text.len()),
        };
        let line_end = if raw_end > pos && text.as_bytes()[raw_end - 1] == b'\r' {
            raw_end - 1
        } else {
            raw_end
        };
        out.push((pos, &text[pos..line_end]));
        pos = next_pos;
    }
    out
}

/// Appends normalized `content` and shifts its tracked spans by the exact
/// number of leading newlines/spaces stripped.
pub(super) fn append_normalized_tracked<S: TrackSink>(
    output: &mut String,
    buf: &mut S::Buf,
    content: &str,
    content_buf: &S::Buf,
    is_pre: bool,
    sink: &S,
) {
    if !sink.is_tracked() {
        append_normalized_content(output, content, is_pre);
        return;
    }
    if content.is_empty() {
        return;
    }
    let base = output.len();
    if output.is_empty() || is_pre {
        output.push_str(content);
        sink.append_shifted(buf, content_buf, 0, content.len(), base);
        return;
    }
    let last_newlines = output.len() - output.trim_end_matches('\n').len();
    let content_newlines = content.len() - content.trim_start_matches('\n').len();
    let total_newlines = last_newlines + content_newlines;

    let mut skip = 0usize;
    if total_newlines > 2 {
        skip = (total_newlines - 2).min(content_newlines);
    }
    if last_newlines == 0
        && content_newlines == 0
        && output.ends_with(' ')
        && content[skip..].starts_with(' ')
    {
        skip += 1;
    }
    output.push_str(&content[skip..]);
    sink.append_shifted(buf, content_buf, skip, content.len(), base);
}

/// Joins block items matching `text::join_blocks` byte-for-byte while
/// preserving every item's tracked spans.
pub(super) fn join_blocks_tracked<S: TrackSink>(
    items: &[(String, S::Buf)],
    sink: &S,
) -> (String, S::Buf) {
    let capacity = items.iter().map(|(s, _)| s.len()).sum();
    let mut result = String::with_capacity(capacity);
    let mut result_buf = sink.new_buf();

    for (content, content_buf) in items {
        let content_len = content.len();
        if content_len == 0 {
            continue;
        }
        let result_len = result.len();
        let left_len = result.trim_end_matches('\n').len();
        let right = content.trim_start_matches('\n');
        let lead = content_len - right.len();

        let max_trimmed_newlines = (result_len - left_len).max(lead);
        let separator_newlines = max_trimmed_newlines.min(2);

        result.truncate(left_len);
        sink.truncate(&mut result_buf, left_len);
        if separator_newlines == 1 {
            result.push('\n');
        } else if separator_newlines == 2 {
            result.push_str("\n\n");
        }
        let insert_pos = result.len();
        result.push_str(right);
        sink.append_shifted(&mut result_buf, content_buf, lead, content_len, insert_pos);
    }
    (result, result_buf)
}

/// Appends `raw` partitioned into `segments` `(start_byte_offset, meta)` while
/// emitting byte-identical Markdown to `write_text` and mapping each output
/// byte back to its originating segment's `(ord, page)`.
fn write_text_tracked(
    raw: &str,
    segments: &[(usize, Option<NodeMeta>)],
    output: &mut String,
    buf: &mut Vec<EmittedSpan>,
    is_pre: bool,
    parent_is_pre: bool,
    trim_leading_spaces: bool,
) {
    if raw.is_empty() {
        return;
    }
    if is_pre {
        if parent_is_pre {
            let escaped = escape_pre_text_if_needed(raw);
            let added_slash = escaped.len() > raw.len();
            let base = output.len();
            output.push_str(escaped.as_ref());
            let mut pos = base;
            for (idx, &(seg_start, meta)) in segments.iter().enumerate() {
                let seg_end = segments.get(idx + 1).map_or(raw.len(), |s| s.0);
                let len = (seg_end - seg_start) + usize::from(idx == 0 && added_slash);
                push_span_vec(buf, pos, pos + len, meta);
                pos += len;
            }
        } else {
            let base = output.len();
            output.push_str(raw);
            for (idx, &(seg_start, meta)) in segments.iter().enumerate() {
                let seg_end = segments.get(idx + 1).map_or(raw.len(), |s| s.0);
                push_span_vec(buf, base + seg_start, base + seg_end, meta);
            }
        }
        return;
    }

    let escaped = escape_if_needed(Cow::Borrowed(raw));
    let escaped_str = escaped.as_ref();
    let mut escaped_segs: Vec<u32> = Vec::with_capacity(escaped_str.len());
    let mut e_pos = 0usize;
    let mut seg_idx = 0usize;

    for (raw_idx, ch) in raw.char_indices() {
        while seg_idx + 1 < segments.len() && segments[seg_idx + 1].0 <= raw_idx {
            seg_idx += 1;
        }
        let tag = u32::try_from(seg_idx).unwrap_or(u32::MAX);
        let ch_len = ch.len_utf8();
        let consumed = if ch == '\\' {
            2
        } else if escaped_str[e_pos..].starts_with(ch) {
            ch_len
        } else {
            1 + ch_len
        };
        escaped_segs.resize(escaped_segs.len() + consumed, tag);
        e_pos += consumed;
    }

    // Compress ASCII whitespace identically to `text::compress_whitespace`.
    let mut compressed = String::with_capacity(escaped_str.len());
    let mut comp_segs: Vec<u32> = Vec::with_capacity(escaped_str.len());
    let mut in_whitespace = false;
    for (byte_idx, ch) in escaped_str.char_indices() {
        let tag = escaped_segs.get(byte_idx).copied().unwrap_or(0);
        if ch.is_ascii_whitespace() {
            if !in_whitespace {
                in_whitespace = true;
                compressed.push(' ');
                comp_segs.push(tag);
            }
        } else {
            in_whitespace = false;
            let ch_len = ch.len_utf8();
            compressed.push(ch);
            comp_segs.resize(comp_segs.len() + ch_len, tag);
        }
    }

    let last_ends_with_space = output.ends_with(' ');
    let drop_lead = if trim_leading_spaces || (compressed.starts_with(' ') && last_ends_with_space)
    {
        compressed.len() - compressed.trim_start_matches(' ').len()
    } else {
        0
    };
    let to_add = &compressed[drop_lead..];
    if to_add.is_empty() {
        return;
    }
    let seg_slice = &comp_segs[drop_lead..];
    let base = output.len();
    output.push_str(to_add);

    let mut run_start = 0usize;
    while run_start < seg_slice.len() {
        let tag = seg_slice[run_start];
        let mut run_end = run_start + 1;
        while run_end < seg_slice.len() && seg_slice[run_end] == tag {
            run_end += 1;
        }
        let meta = usize::try_from(tag)
            .ok()
            .and_then(|idx| segments.get(idx))
            .and_then(|s| s.1);
        push_span_vec(buf, base + run_start, base + run_end, meta);
        run_start = run_end;
    }
}

/// Converts final rendered Markdown + emitted spans + pre-order unavailable
/// marks into a [`CanonicalExtraction`] in one O(N) pass, using suffix-min
/// document order so hoisted `<thead>` rows never pull earlier unavailable
/// boundaries past later body rows.
pub(super) fn finalize_canonical_extraction(
    markdown: String,
    spans: &[EmittedSpan],
    unavailable: &[UnavailableMark],
) -> CanonicalExtraction {
    let mut suffix_min_ord = vec![0u32; spans.len()];
    let mut min_ord = u32::MAX;
    for i in (0..spans.len()).rev() {
        min_ord = min_ord.min(spans[i].ord);
        suffix_min_ord[i] = min_ord;
    }

    let mut page_spans: Vec<PageByteSpan> = Vec::new();
    let mut unavailable_ranges: Vec<UnavailableRange> = Vec::new();
    let mut prev_end = 0usize;
    let mut separated = true;
    let mut u_idx = 0usize;

    for (i, span) in spans.iter().enumerate() {
        let next_min_ord = suffix_min_ord[i];
        while u_idx < unavailable.len() && unavailable[u_idx].ord < next_min_ord {
            let mark = &unavailable[u_idx];
            let pos = prev_end as u64;
            unavailable_ranges.push(UnavailableRange {
                start: pos,
                end: pos,
                unit: RangeUnit::Utf8Bytes,
                page: mark.page,
                reason: mark.reason.clone(),
            });
            separated = true;
            u_idx += 1;
        }

        if let Some(page) = span.page {
            if !separated
                && let Some(last) = page_spans.last_mut()
                && last.page == page
            {
                last.end = span.end;
            } else {
                page_spans.push(PageByteSpan {
                    page,
                    start: span.start,
                    end: span.end,
                });
            }
            separated = false;
        } else {
            separated = true;
        }
        prev_end = span.end;
    }

    while u_idx < unavailable.len() {
        let mark = &unavailable[u_idx];
        let pos = prev_end as u64;
        unavailable_ranges.push(UnavailableRange {
            start: pos,
            end: pos,
            unit: RangeUnit::Utf8Bytes,
            page: mark.page,
            reason: mark.reason.clone(),
        });
        u_idx += 1;
    }

    CanonicalExtraction {
        markdown,
        page_spans,
        unavailable_ranges,
    }
}
