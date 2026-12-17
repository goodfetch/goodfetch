//! Zero-cost in-renderer byte-offset tracking for canonical Markdown
//! extraction (`#4757` / `#4864`): [`NoTrack`] is a zero-sized sink that
//! compiles away completely for plain `{ markdown: true }`, while [`SpanTrack`]
//! records exact UTF-8 byte spans, pre-order DOM indices, and page numbers
//! directly as Markdown is emitted—eliminating post-hoc string alignment.

use dom_query::NodeRef;

use super::finalize::write_text_tracked;
use super::text::{append_normalized_content, trim_end_document_whitespace};
use crate::passages::{DomMarkerMap, NodeMeta, TextSplit};

/// One contiguous UTF-8 byte span in rendered Markdown mapped to its source
/// DOM node's pre-order index and optional 1-based page number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EmittedSpan {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) ord: u32,
    pub(super) page: Option<u32>,
}

/// An unavailable boundary pinned to a specific rendered byte offset (used when
/// a table `<thead>` or `<caption>` is hoisted ahead of earlier DOM siblings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PinnedUnavailable {
    pub(super) offset: usize,
    pub(super) mark_idx: usize,
}

/// Tracked span buffer collected by [`SpanTrack`].
#[derive(Default)]
pub(super) struct SpanBuf {
    pub(super) spans: Vec<EmittedSpan>,
    pub(super) pinned: Vec<PinnedUnavailable>,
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

    fn closing_meta(
        &self,
        node: NodeRef<'_>,
        buf: &Self::Buf,
        fallback: Option<NodeMeta>,
    ) -> Option<NodeMeta>;

    fn inherit_page_in(
        &self,
        meta: Option<NodeMeta>,
        inner: &Self::Buf,
        start: usize,
        end: usize,
    ) -> Option<NodeMeta>;

    fn inherit_page_segments(
        &self,
        meta: Option<NodeMeta>,
        segments: &[(usize, Option<NodeMeta>)],
    ) -> Option<NodeMeta>;

    fn inherit_table_row_page(
        &self,
        meta: Option<NodeMeta>,
        end_meta: Option<NodeMeta>,
        cells: &[(String, Self::Buf)],
    ) -> (Option<NodeMeta>, Option<NodeMeta>);

    fn pin_subtree_unavailable(
        &self,
        subtree: NodeRef<'_>,
        buf: &mut Self::Buf,
        range_start: usize,
        range_end: usize,
    );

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
    fn closing_meta(
        &self,
        _node: NodeRef<'_>,
        _buf: &(),
        _fallback: Option<NodeMeta>,
    ) -> Option<NodeMeta> {
        None
    }

    #[inline]
    fn inherit_page_in(
        &self,
        _meta: Option<NodeMeta>,
        _inner: &(),
        _start: usize,
        _end: usize,
    ) -> Option<NodeMeta> {
        None
    }

    #[inline]
    fn inherit_page_segments(
        &self,
        _meta: Option<NodeMeta>,
        _segments: &[(usize, Option<NodeMeta>)],
    ) -> Option<NodeMeta> {
        None
    }

    #[inline]
    fn inherit_table_row_page(
        &self,
        meta: Option<NodeMeta>,
        end_meta: Option<NodeMeta>,
        _cells: &[(String, ())],
    ) -> (Option<NodeMeta>, Option<NodeMeta>) {
        (meta, end_meta)
    }

    #[inline]
    fn pin_subtree_unavailable(
        &self,
        _subtree: NodeRef<'_>,
        _buf: &mut (),
        _range_start: usize,
        _range_end: usize,
    ) {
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
    type Buf = SpanBuf;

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

    fn push_span(&self, buf: &mut SpanBuf, start: usize, end: usize, meta: Option<NodeMeta>) {
        push_span_vec(&mut buf.spans, start, end, meta);
    }

    fn append_shifted(
        &self,
        dst: &mut SpanBuf,
        src: &SpanBuf,
        trim_start: usize,
        trim_end: usize,
        offset: usize,
    ) {
        append_shifted_vec(&mut dst.spans, &src.spans, trim_start, trim_end, offset);
        append_shifted_pinned(&mut dst.pinned, &src.pinned, trim_start, trim_end, offset);
    }

    fn truncate(&self, buf: &mut SpanBuf, new_len: usize) {
        truncate_spans(&mut buf.spans, new_len);
        for p in &mut buf.pinned {
            if p.offset > new_len {
                p.offset = new_len;
            }
        }
    }

    fn trim_range(&self, buf: &mut SpanBuf, start: usize, end: usize) {
        let mut out = Vec::with_capacity(buf.spans.len());
        append_shifted_vec(&mut out, &buf.spans, start, end, 0);
        buf.spans = out;
        if !buf.pinned.is_empty() {
            let mut out_pinned = Vec::with_capacity(buf.pinned.len());
            append_shifted_pinned(&mut out_pinned, &buf.pinned, start, end, 0);
            buf.pinned = out_pinned;
        }
    }

    fn max_ord(&self, buf: &SpanBuf, fallback: Option<NodeMeta>) -> Option<NodeMeta> {
        let max_span_ord = buf.spans.iter().map(|s| s.ord).max();
        match (fallback, max_span_ord) {
            (Some(meta), Some(ord)) => Some(NodeMeta {
                ord: meta.ord.max(ord),
                page: meta.page,
            }),
            (Some(meta), None) => Some(meta),
            (None, Some(_)) => buf.spans.last().map(|s| NodeMeta {
                ord: s.ord,
                page: s.page,
            }),
            (None, None) => None,
        }
    }

    fn closing_meta(
        &self,
        node: NodeRef<'_>,
        buf: &SpanBuf,
        fallback: Option<NodeMeta>,
    ) -> Option<NodeMeta> {
        let end_meta = self.max_ord(buf, fallback);
        let Some(&sub_end) = self.markers.subtree_end.get(&node.id) else {
            return end_meta;
        };
        end_meta.map(|meta| NodeMeta {
            ord: meta.ord.max(sub_end),
            page: meta.page,
        })
    }

    fn inherit_page_in(
        &self,
        meta: Option<NodeMeta>,
        inner: &SpanBuf,
        start: usize,
        end: usize,
    ) -> Option<NodeMeta> {
        inherit_page_meta_in(meta, &inner.spans, start, end)
    }

    fn inherit_page_segments(
        &self,
        meta: Option<NodeMeta>,
        segments: &[(usize, Option<NodeMeta>)],
    ) -> Option<NodeMeta> {
        let m = meta?;
        if m.page.is_some() {
            return Some(m);
        }
        let mut uniform: Option<u32> = None;
        for &(_, seg_meta) in segments {
            let Some(page) = seg_meta.and_then(|s| s.page) else {
                return Some(m);
            };
            match uniform {
                None => uniform = Some(page),
                Some(prev) if prev == page => {}
                Some(_) => return Some(m),
            }
        }
        Some(NodeMeta {
            ord: m.ord,
            page: uniform,
        })
    }

    fn inherit_table_row_page(
        &self,
        meta: Option<NodeMeta>,
        end_meta: Option<NodeMeta>,
        cells: &[(String, SpanBuf)],
    ) -> (Option<NodeMeta>, Option<NodeMeta>) {
        let Some(m) = meta else {
            return (meta, end_meta);
        };
        if m.page.is_some() {
            return (meta, end_meta);
        }
        let mut uniform: Option<u32> = None;
        for (_, cell_buf) in cells {
            for span in &cell_buf.spans {
                let Some(page) = span.page else {
                    return (meta, end_meta);
                };
                match uniform {
                    None => uniform = Some(page),
                    Some(prev) if prev == page => {}
                    Some(_) => return (meta, end_meta),
                }
            }
        }
        let Some(page) = uniform else {
            return (meta, end_meta);
        };
        (
            Some(NodeMeta {
                ord: m.ord,
                page: Some(page),
            }),
            end_meta.map(|em| NodeMeta {
                ord: em.ord,
                page: em.page.or(Some(page)),
            }),
        )
    }

    fn pin_subtree_unavailable(
        &self,
        subtree: NodeRef<'_>,
        buf: &mut SpanBuf,
        range_start: usize,
        range_end: usize,
    ) {
        if self.markers.unavailable.is_empty() {
            return;
        }
        let Some(&sub_meta) = self.markers.nodes.get(&subtree.id) else {
            return;
        };
        let Some(&sub_end_ord) = self.markers.subtree_end.get(&subtree.id) else {
            return;
        };
        let first = self
            .markers
            .unavailable
            .partition_point(|mark| mark.ord < sub_meta.ord);
        for (mark_idx, mark) in self.markers.unavailable.iter().enumerate().skip(first) {
            if mark.ord >= sub_end_ord {
                break;
            }
            let mut pin_offset = range_end;
            let mut prev_end = range_start;
            for span in &buf.spans {
                if span.end <= range_start || span.start >= range_end {
                    continue;
                }
                if span.ord > mark.ord {
                    pin_offset = prev_end;
                    break;
                }
                prev_end = span.end.min(range_end);
            }
            buf.pinned.push(PinnedUnavailable {
                offset: pin_offset,
                mark_idx,
            });
        }
    }

    fn remap_heading(
        &self,
        node_meta: Option<NodeMeta>,
        level: u8,
        content: &str,
        src: &SpanBuf,
        dst: &mut SpanBuf,
    ) {
        let open_meta = inherit_page_meta_in(node_meta, &src.spans, 0, content.len());
        let mut out_pos = 2usize;
        if content.is_empty() {
            push_span_vec(
                &mut dst.spans,
                out_pos,
                out_pos + usize::from(level),
                open_meta,
            );
            return;
        }
        let prefix_len = usize::from(level) + 1;
        for (idx, (line_start, raw_line)) in lines_with_offsets(content).into_iter().enumerate() {
            let trimmed = raw_line.trim_end();
            if idx == 0 {
                if trimmed.is_empty() {
                    let hash_len = usize::from(level);
                    push_span_vec(&mut dst.spans, out_pos, out_pos + hash_len, open_meta);
                    out_pos += hash_len;
                } else {
                    push_span_vec(&mut dst.spans, out_pos, out_pos + prefix_len, open_meta);
                    out_pos += prefix_len;
                    append_shifted_vec(
                        &mut dst.spans,
                        &src.spans,
                        line_start,
                        line_start + trimmed.len(),
                        out_pos,
                    );
                    out_pos += trimmed.len();
                }
            } else {
                out_pos += 1;
                append_shifted_vec(
                    &mut dst.spans,
                    &src.spans,
                    line_start,
                    line_start + trimmed.len(),
                    out_pos,
                );
                out_pos += trimmed.len();
            }
        }
    }

    fn remap_indented(
        &self,
        src: &SpanBuf,
        text: &str,
        indent: usize,
        trim_line_end: bool,
        first_line_offset: usize,
        dst: &mut SpanBuf,
    ) {
        if indent == 0 {
            append_shifted_vec(&mut dst.spans, &src.spans, 0, text.len(), first_line_offset);
            append_shifted_pinned(
                &mut dst.pinned,
                &src.pinned,
                0,
                text.len(),
                first_line_offset,
            );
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
                if let Some(meta) = first_span_in(&src.spans, line_start, line_end) {
                    push_span_vec(&mut dst.spans, out_pos, out_pos + indent, Some(meta));
                }
                out_pos += indent;
            }
            append_shifted_vec(&mut dst.spans, &src.spans, line_start, line_end, out_pos);
            remap_line_pinned(
                &mut dst.pinned,
                &src.pinned,
                line_start,
                line_start + raw_line.len(),
                line.len(),
                out_pos,
            );
            out_pos += line.len();
        }
    }

    fn remap_blockquote(
        &self,
        src: &SpanBuf,
        content: &str,
        prefix_offset: usize,
        dst: &mut SpanBuf,
    ) {
        let mut out_pos = prefix_offset;
        for (idx, (line_start, line)) in lines_with_offsets(content).into_iter().enumerate() {
            if idx > 0 {
                out_pos += 1;
            }
            let line_end = line_start + line.len();
            if !line.is_empty()
                && let Some(meta) = first_span_in(&src.spans, line_start, line_end)
            {
                push_span_vec(&mut dst.spans, out_pos, out_pos + 2, Some(meta));
            }
            out_pos += 2;
            append_shifted_vec(&mut dst.spans, &src.spans, line_start, line_end, out_pos);
            remap_line_pinned(
                &mut dst.pinned,
                &src.pinned,
                line_start,
                line_end,
                line.len(),
                out_pos,
            );
            out_pos += line.len();
        }
    }

    fn remap_table_cell(&self, src: &SpanBuf, raw_content: &str) -> (String, SpanBuf) {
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
            while span_idx < src.spans.len() && src.spans[span_idx].end <= byte_idx {
                span_idx += 1;
            }
            let meta = src.spans.get(span_idx).and_then(|s| {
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
        (
            out,
            SpanBuf {
                spans,
                pinned: Vec::new(),
            },
        )
    }

    fn write_text_segments(
        &self,
        raw: &str,
        segments: &[(usize, Option<NodeMeta>)],
        output: &mut String,
        buf: &mut SpanBuf,
        is_pre: bool,
        parent_is_pre: bool,
        trim_leading_spaces: bool,
    ) {
        write_text_tracked(
            raw,
            segments,
            output,
            &mut buf.spans,
            is_pre,
            parent_is_pre,
            trim_leading_spaces,
        );
    }
}

pub(super) fn push_span_vec(
    buf: &mut Vec<EmittedSpan>,
    start: usize,
    end: usize,
    meta: Option<NodeMeta>,
) {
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

fn inherit_page_meta_in(
    meta: Option<NodeMeta>,
    spans: &[EmittedSpan],
    start: usize,
    end: usize,
) -> Option<NodeMeta> {
    let m = meta?;
    if m.page.is_some() || start >= end {
        return Some(m);
    }
    let mut uniform: Option<u32> = None;
    for span in spans {
        if span.end <= start || span.start >= end {
            continue;
        }
        let Some(page) = span.page else {
            return Some(m);
        };
        match uniform {
            None => uniform = Some(page),
            Some(prev) if prev == page => {}
            Some(_) => return Some(m),
        }
    }
    Some(NodeMeta {
        ord: m.ord,
        page: uniform,
    })
}

fn append_shifted_pinned(
    dst: &mut Vec<PinnedUnavailable>,
    src: &[PinnedUnavailable],
    trim_start: usize,
    trim_end: usize,
    offset: usize,
) {
    if src.is_empty() {
        return;
    }
    for &p in src {
        if p.offset >= trim_start && p.offset <= trim_end {
            dst.push(PinnedUnavailable {
                offset: offset + (p.offset - trim_start),
                mark_idx: p.mark_idx,
            });
        }
    }
}

fn remap_line_pinned(
    dst: &mut Vec<PinnedUnavailable>,
    src: &[PinnedUnavailable],
    line_start: usize,
    raw_line_end: usize,
    trimmed_len: usize,
    out_pos: usize,
) {
    if src.is_empty() {
        return;
    }
    for &p in src {
        if p.offset >= line_start && p.offset <= raw_line_end {
            dst.push(PinnedUnavailable {
                offset: out_pos + (p.offset - line_start).min(trimmed_len),
                mark_idx: p.mark_idx,
            });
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
