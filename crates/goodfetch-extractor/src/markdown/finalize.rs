//! Tracked text emission and final [`CanonicalExtraction`] assembly for
//! [`super::track`].

use std::borrow::Cow;

use goodfetch_protocol::page::{RangeUnit, UnavailableRange};

use super::text::{escape_if_needed, escape_pre_text_if_needed};
use super::track::{EmittedSpan, PinnedUnavailable, SpanBuf, push_span_vec};
use crate::passages::{CanonicalExtraction, NodeMeta, PageByteSpan, UnavailableMark};

/// Appends `raw` partitioned into `segments` `(start_byte_offset, meta)` while
/// emitting byte-identical Markdown to `write_text` and mapping each output
/// byte back to its originating segment's `(ord, page)`.
pub(super) fn write_text_tracked(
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

fn push_zero_width_unavailable(
    out: &mut Vec<UnavailableRange>,
    offset: usize,
    mark: &UnavailableMark,
) {
    let pos = offset as u64;
    out.push(UnavailableRange {
        start: pos,
        end: pos,
        unit: RangeUnit::Utf8Bytes,
        page: mark.page,
        reason: mark.reason.clone(),
    });
}

/// Converts final rendered Markdown + emitted spans + pre-order unavailable
/// marks into a [`CanonicalExtraction`] in one O(N) pass, using suffix-min
/// document order so hoisted `<thead>` rows never pull earlier unavailable
/// boundaries past later body rows and placing explicitly pinned hoisted
/// boundaries at their exact rendered positions without duplication.
pub(super) fn finalize_canonical_extraction(
    markdown: String,
    buf: &SpanBuf,
    unavailable: &[UnavailableMark],
) -> CanonicalExtraction {
    let spans = &buf.spans;
    let mut suffix_min_ord = vec![0u32; spans.len()];
    let mut min_ord = u32::MAX;
    for i in (0..spans.len()).rev() {
        min_ord = min_ord.min(spans[i].ord);
        suffix_min_ord[i] = min_ord;
    }

    let mut consumed = vec![false; unavailable.len()];
    let mut pinned: Vec<PinnedUnavailable> = Vec::with_capacity(buf.pinned.len());
    for &p in &buf.pinned {
        if let Some(slot) = consumed.get_mut(p.mark_idx)
            && !*slot
        {
            *slot = true;
            pinned.push(p);
        }
    }
    pinned.sort_by_key(|p| (p.offset, p.mark_idx));

    let mut page_spans: Vec<PageByteSpan> = Vec::new();
    let mut unavailable_ranges: Vec<UnavailableRange> = Vec::new();
    let mut prev_end = 0usize;
    let mut separated = true;
    let mut u_idx = 0usize;
    let mut p_idx = 0usize;

    for (i, span) in spans.iter().enumerate() {
        while p_idx < pinned.len() && pinned[p_idx].offset <= span.start {
            let pin = pinned[p_idx];
            push_zero_width_unavailable(
                &mut unavailable_ranges,
                pin.offset,
                &unavailable[pin.mark_idx],
            );
            separated = true;
            p_idx += 1;
        }
        let next_min_ord = suffix_min_ord[i];
        while u_idx < unavailable.len() && unavailable[u_idx].ord < next_min_ord {
            if !consumed[u_idx] {
                push_zero_width_unavailable(&mut unavailable_ranges, prev_end, &unavailable[u_idx]);
                separated = true;
            }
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

    while p_idx < pinned.len() {
        let pin = pinned[p_idx];
        push_zero_width_unavailable(
            &mut unavailable_ranges,
            pin.offset,
            &unavailable[pin.mark_idx],
        );
        p_idx += 1;
    }

    while u_idx < unavailable.len() {
        if !consumed[u_idx] {
            push_zero_width_unavailable(&mut unavailable_ranges, prev_end, &unavailable[u_idx]);
        }
        u_idx += 1;
    }

    if !pinned.is_empty() {
        unavailable_ranges.sort_by_key(|range| (range.start, range.end));
    }

    CanonicalExtraction {
        markdown,
        page_spans,
        unavailable_ranges,
    }
}
