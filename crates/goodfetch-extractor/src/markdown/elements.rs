//! Block and inline HTML element renderers parameterized on [`TrackSink`] for
//! [`super`] so plain Markdown (`NoTrack`) and tracked canonical extraction
//! (`SpanTrack`) share one single formatter.

use dom_query::{NodeData as PageData, NodeRef};

use super::text::{
    decimal_digits, escape_link_destination, indent_text_except_first_line, inline_code_delimiter,
    longest_run, process_anchor_title, strip_leading_whitespace,
    strip_trailing_document_whitespace, strip_trailing_whitespace, trim_document_whitespace,
    trim_end_document_whitespace, trim_newlines, trim_start_document_whitespace,
};
use super::track::{TrackSink, join_blocks_tracked};
use super::{
    MAX_DEPTH, TagKind, WalkContext, collect_text_segments, single_text_child, tag_of,
    walk_element, walk_element_children, walk_flattened, write_text_node,
};
use crate::passages::NodeMeta;

pub(super) fn render_block<'a, S: TrackSink>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(node, &mut inner, &mut ibuf, deferred, child_ctx, true, sink);
    let lead = inner.len() - inner.trim_start_matches('\n').len();
    let content = inner.trim_matches('\n');
    let mut out = String::with_capacity(content.len() + 4);
    out.push_str("\n\n");
    out.push_str(content);
    out.push_str("\n\n");
    let mut obuf = sink.new_buf();
    sink.append_shifted(&mut obuf, &ibuf, lead, lead + content.len(), 2);
    (out, obuf)
}

pub(super) fn render_heading<'a, S: TrackSink>(
    node: NodeRef<'a>,
    level: u8,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(node, &mut inner, &mut ibuf, deferred, child_ctx, true, sink);
    let trimmed_ws = trim_document_whitespace(&inner);
    let ws_lead = inner.len() - trim_start_document_whitespace(&inner).len();
    let nl_lead = trimmed_ws.len() - trimmed_ws.trim_start_matches('\n').len();
    let content = trimmed_ws.trim_matches('\n');
    let content_start = ws_lead + nl_lead;
    let content_end = content_start + content.len();

    let mut heading = String::with_capacity(usize::from(level) + 1 + content.len());
    for _ in 0..level {
        heading.push('#');
    }
    heading.push(' ');
    heading.push_str(content);

    let line = heading
        .trim_matches('\n')
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join(" ");
    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let mut cbuf = sink.new_buf();
        sink.append_shifted(&mut cbuf, &ibuf, content_start, content_end, 0);
        sink.remap_heading(child_ctx.inherited_meta, level, content, &cbuf, &mut obuf);
    }
    (format!("\n\n{line}\n\n"), obuf)
}

pub(super) fn render_pre<'a, S: TrackSink>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    let one_code = node.first_child().is_some_and(|first| {
        first.next_sibling().is_none() && tag_of(first) == Some(TagKind::Code)
    });
    if one_code {
        return Some(render_block(node, child_ctx, deferred, sink));
    }

    let mut raw = String::new();
    let mut raw_buf = sink.new_buf();
    collect_raw_text(node, &mut raw, &mut raw_buf, child_ctx.inherited_meta, sink);
    let text = raw.trim_end_matches('\n');
    if text.is_empty() {
        return None;
    }
    let fence = "`".repeat(longest_run(text, '`').max(2) + 1);
    let out = format!("\n\n{fence}\n{text}\n{fence}\n\n");
    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let open_meta = sink.inherit_page_in(child_ctx.inherited_meta, &raw_buf, 0, text.len());
        let open_start = 2;
        let open_end = open_start + fence.len();
        sink.push_span(&mut obuf, open_start, open_end, open_meta);
        let text_start = open_end + 1;
        sink.append_shifted(&mut obuf, &raw_buf, 0, text.len(), text_start);
        let close_start = text_start + text.len() + 1;
        let end_meta = sink.max_ord(&obuf, open_meta);
        sink.push_span(&mut obuf, close_start, close_start + fence.len(), end_meta);
    }
    Some((out, obuf))
}

fn collect_raw_text<S: TrackSink>(
    root: NodeRef<'_>,
    text: &mut String,
    buf: &mut S::Buf,
    inherited: Option<NodeMeta>,
    sink: &S,
) {
    let mut stack: Vec<(NodeRef<'_>, Option<NodeMeta>)> =
        root.children_it(true).map(|c| (c, inherited)).collect();
    while let Some((node, cur_meta)) = stack.pop() {
        let meta = sink.resolve_meta(node, cur_meta);
        let _ = node.query(|n| {
            let PageData::Text { contents } = &n.data else {
                return;
            };
            if !sink.is_tracked() {
                text.push_str(contents);
                return;
            }
            if let Some(splits) = sink.node_splits(node)
                && !splits.is_empty()
            {
                let mut segments = Vec::with_capacity(splits.len() + 1);
                collect_text_segments(node, 0, meta, sink, &mut segments);
                let base = text.len();
                text.push_str(contents);
                for (idx, &(seg_start, seg_meta)) in segments.iter().enumerate() {
                    let seg_end = segments.get(idx + 1).map_or(contents.len(), |s| s.0);
                    sink.push_span(buf, base + seg_start, base + seg_end, seg_meta);
                }
            } else {
                let start = text.len();
                text.push_str(contents);
                sink.push_span(buf, start, text.len(), meta);
            }
        });
        if node.is_element() {
            stack.extend(node.children_it(true).map(|c| (c, meta)));
        }
    }
}

pub(super) fn render_code<'a, S: TrackSink>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(
        node, &mut inner, &mut ibuf, deferred, child_ctx, false, sink,
    );
    if parent_tag == Some(TagKind::Pre) {
        format_code_block_content_tracked(node, &inner, &ibuf, child_ctx.inherited_meta, sink)
    } else {
        format_inline_code_tracked(&inner, &ibuf, child_ctx.inherited_meta, sink)
    }
}

pub(super) fn format_code_block_content(node: NodeRef<'_>, content: &str) -> String {
    let content = content.strip_suffix('\n').unwrap_or(content);
    let fence = "`".repeat(longest_run(content, '`').max(2) + 1);
    let language = find_language(node).or_else(|| node.parent().and_then(find_language));
    let mut result = String::with_capacity(
        fence.len() * 2 + language.as_ref().map_or(0, String::len) + content.len() + 2,
    );
    result.push_str(&fence);
    if let Some(lang) = language {
        result.push_str(&lang);
    }
    result.push('\n');
    result.push_str(content);
    result.push('\n');
    result.push_str(&fence);
    result
}

pub(super) fn format_code_block_content_tracked<S: TrackSink>(
    node: NodeRef<'_>,
    content: &str,
    content_buf: &S::Buf,
    node_meta: Option<NodeMeta>,
    sink: &S,
) -> (String, S::Buf) {
    let trimmed = content.strip_suffix('\n').unwrap_or(content);
    let fence = "`".repeat(longest_run(trimmed, '`').max(2) + 1);
    let language = find_language(node).or_else(|| node.parent().and_then(find_language));
    let lang_len = language.as_ref().map_or(0, String::len);
    let mut result = String::with_capacity(fence.len() * 2 + lang_len + trimmed.len() + 2);
    result.push_str(&fence);
    if let Some(lang) = &language {
        result.push_str(lang);
    }
    let open_end = result.len();
    result.push('\n');
    let body_start = result.len();
    result.push_str(trimmed);
    result.push('\n');
    let close_start = result.len();
    result.push_str(&fence);

    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let open_meta = sink.inherit_page_in(node_meta, content_buf, 0, trimmed.len());
        sink.push_span(&mut obuf, 0, open_end, open_meta);
        sink.append_shifted(&mut obuf, content_buf, 0, trimmed.len(), body_start);
        let end_meta = sink.max_ord(&obuf, open_meta);
        sink.push_span(&mut obuf, close_start, result.len(), end_meta);
    }
    (result, obuf)
}

fn find_language(node: NodeRef<'_>) -> Option<String> {
    node.query(|n| {
        let PageData::Element(el) = &n.data else {
            return None;
        };
        el.attrs
            .iter()
            .find(|attr| attr.name.local.as_ref() == "class")
            .and_then(|attr| {
                attr.value
                    .split(' ')
                    .find_map(|cls| cls.strip_prefix("language-"))
                    .map(str::to_owned)
            })
    })
    .flatten()
}

pub(super) fn format_inline_code_tracked<S: TrackSink>(
    content: &str,
    content_buf: &S::Buf,
    node_meta: Option<NodeMeta>,
    sink: &S,
) -> (String, S::Buf) {
    let lead = content.len() - trim_start_document_whitespace(content).len();
    let trimmed = trim_document_whitespace(content);
    let delimiter = inline_code_delimiter(trimmed);
    let needs_padding = trimmed.starts_with('`') || trimmed.ends_with('`');
    let out = if needs_padding {
        format!("{delimiter} {trimmed} {delimiter}")
    } else {
        format!("{delimiter}{trimmed}{delimiter}")
    };
    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let open_meta = sink.inherit_page_in(node_meta, content_buf, lead, lead + trimmed.len());
        let pad = usize::from(needs_padding);
        let body_start = delimiter.len() + pad;
        sink.push_span(&mut obuf, 0, body_start, open_meta);
        sink.append_shifted(
            &mut obuf,
            content_buf,
            lead,
            lead + trimmed.len(),
            body_start,
        );
        let close_start = body_start + trimmed.len();
        let end_meta = sink.max_ord(&obuf, open_meta);
        sink.push_span(&mut obuf, close_start, out.len(), end_meta);
    }
    (out, obuf)
}

pub(super) fn anchor_attrs(node: NodeRef<'_>) -> (Option<String>, Option<String>) {
    node.query(|n| {
        let PageData::Element(el) = &n.data else {
            return (None, None);
        };
        let mut href = None;
        let mut title = None;
        for attr in &el.attrs {
            match attr.name.local.as_ref() {
                "href" => href = Some(attr.value.to_string()),
                "title" => title = Some(attr.value.to_string()),
                _ => {}
            }
        }
        (href, title)
    })
    .unwrap_or((None, None))
}

pub(super) fn render_anchor<'a, S: TrackSink>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let (href, title) = anchor_attrs(node);
    let mut content = String::new();
    let mut cbuf = sink.new_buf();
    walk_element_children(
        node,
        &mut content,
        &mut cbuf,
        deferred,
        child_ctx,
        false,
        sink,
    );
    let Some(href) = href else {
        return (content, cbuf);
    };
    let title = title.map(|t| process_anchor_title(&t));
    let link = escape_link_destination(&href);
    let out = build_inlined_anchor(&content, link.as_ref(), title.as_deref());
    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let lead = content.len() - trim_start_document_whitespace(&content).len();
        let (trimmed, trailing_ws) = strip_trailing_document_whitespace(&content[lead..]);
        let trimmed_end = lead + trimmed.len();
        let trailing_len = trailing_ws.map_or(0, str::len);
        let open_meta = sink.inherit_page_in(child_ctx.inherited_meta, &cbuf, lead, trimmed_end);
        sink.push_span(&mut obuf, 0, 1, open_meta);
        sink.append_shifted(&mut obuf, &cbuf, lead, trimmed_end, 1);
        let close_start = 1 + trimmed.len();
        let close_end = out.len() - trailing_len;
        let end_meta = sink.max_ord(&obuf, open_meta);
        sink.push_span(&mut obuf, close_start, close_end, end_meta);
        if trailing_len > 0 {
            sink.append_shifted(&mut obuf, &cbuf, trimmed_end, content.len(), close_end);
        }
    }
    (out, obuf)
}

pub(super) fn build_inlined_anchor(content: &str, link: &str, title: Option<&str>) -> String {
    let has_spaces = link.contains(' ');
    let content = trim_start_document_whitespace(content);
    let (content, trailing_ws) = strip_trailing_document_whitespace(content);
    let mut result = String::with_capacity(
        content.len()
            + link.len()
            + title.map_or(0, |t| t.len() + 3)
            + trailing_ws.map_or(0, str::len)
            + usize::from(has_spaces) * 2
            + 4,
    );
    result.push('[');
    result.push_str(content);
    result.push_str("](");
    if has_spaces {
        result.push('<');
    }
    result.push_str(link);
    if has_spaces {
        result.push('>');
    }
    if let Some(title) = title {
        result.push_str(" \"");
        result.push_str(title);
        result.push('"');
    }
    result.push(')');
    if let Some(ws) = trailing_ws {
        result.push_str(ws);
    }
    result
}

pub(super) fn render_img(node: NodeRef<'_>) -> Option<String> {
    let (link, alt, title) = node.query(|n| {
        let PageData::Element(el) = &n.data else {
            return (None, None, None);
        };
        let mut link = None;
        let mut alt = None;
        let mut title = None;
        for attr in &el.attrs {
            match attr.name.local.as_ref() {
                "href" | "src" => link = Some(attr.value.to_string()),
                "alt" => alt = Some(attr.value.to_string()),
                "title" => title = Some(attr.value.to_string()),
                _ => {}
            }
        }
        (link, alt, title)
    })?;
    let link = link?;
    let link = escape_link_destination(&link);
    let has_spaces = link.contains(' ');
    let alt = alt.map(|text| process_anchor_title(&text));
    let title = title.map(|text| process_anchor_title(&text));

    let mut result = String::with_capacity(
        alt.as_ref().map_or(0, String::len)
            + link.len()
            + title.as_ref().map_or(0, |t| t.len() + 3)
            + usize::from(has_spaces) * 2
            + 5,
    );
    result.push_str("![");
    if let Some(alt) = &alt {
        result.push_str(alt);
    }
    result.push_str("](");
    if has_spaces {
        result.push('<');
    }
    result.push_str(link.as_ref());
    if has_spaces {
        result.push('>');
    }
    if let Some(title) = &title {
        result.push_str(" \"");
        result.push_str(title);
        result.push('"');
    }
    result.push(')');
    Some(result)
}

pub(super) fn render_ul<'a, S: TrackSink>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(node, &mut inner, &mut ibuf, deferred, child_ctx, true, sink);
    wrap_list(&inner, &ibuf, parent_tag, sink)
}

fn ol_start_index(node: NodeRef<'_>) -> usize {
    node.query(|n| {
        let PageData::Element(el) = &n.data else {
            return 1;
        };
        el.attrs
            .iter()
            .find(|attr| attr.name.local.as_ref() == "start")
            .and_then(|attr| attr.value.parse::<i32>().ok())
            .map_or(1, |value| usize::try_from(value.max(1)).unwrap_or(1))
    })
    .unwrap_or(1)
}

pub(super) fn render_ol<'a, S: TrackSink>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    let start_idx = ol_start_index(node);

    if child_ctx.depth >= MAX_DEPTH {
        let mut inner = String::new();
        let mut ibuf = sink.new_buf();
        walk_element_children(node, &mut inner, &mut ibuf, deferred, child_ctx, true, sink);
        return wrap_list(&inner, &ibuf, parent_tag, sink);
    }

    let mut items: Vec<(String, S::Buf, bool, Option<NodeMeta>)> = Vec::new();
    let mut li_count = 0usize;

    for child in node.children_it(false) {
        let mut item_output = String::new();
        let mut item_buf = sink.new_buf();
        let child_kind = tag_of(child);
        if child.is_text() {
            write_text_node(
                child,
                &mut item_output,
                &mut item_buf,
                child_ctx,
                true,
                sink,
            );
            items.push((item_output, item_buf, false, None));
        } else if let Some(kind) = child_kind {
            let child_meta = sink.resolve_meta(child, child_ctx.inherited_meta);
            walk_element(
                child,
                kind,
                &mut item_output,
                &mut item_buf,
                deferred,
                child_ctx,
                sink,
            );
            if !deferred.is_empty() {
                let drained = std::mem::take(deferred);
                walk_flattened(
                    &drained,
                    &mut item_output,
                    &mut item_buf,
                    child_ctx,
                    false,
                    sink,
                );
            }
            let is_li = kind == TagKind::Li;
            if is_li {
                li_count += 1;
            }
            items.push((item_output, item_buf, is_li, child_meta));
        }
    }

    let highest_index = start_idx.saturating_add(li_count).saturating_sub(1);
    let max_digits = decimal_digits(highest_index);
    let mut curr_li_idx = start_idx.saturating_sub(1);

    let contents: Vec<(String, S::Buf)> = items
        .into_iter()
        .map(|(text, ibuf, is_li, child_meta)| {
            if !is_li {
                return (text, ibuf);
            }
            curr_li_idx += 1;
            let index_str = curr_li_idx.to_string();
            let spacing_len = 1 + max_digits.saturating_sub(index_str.len());
            let spacing = " ".repeat(spacing_len);
            let body = text.trim_start_matches('\n');
            let lead = text.len() - body.len();
            let prefix_len = index_str.len() + 1 + spacing_len;
            let indented = indent_text_except_first_line(body, prefix_len, true);
            let formatted = format!("\n{index_str}.{spacing}{indented}");
            let mut obuf = sink.new_buf();
            if sink.is_tracked() {
                let mut trimmed_buf = sink.new_buf();
                sink.append_shifted(&mut trimmed_buf, &ibuf, lead, text.len(), 0);
                let first_line_end = body.find('\n').unwrap_or(body.len());
                let open_meta = sink.inherit_page_in(child_meta, &trimmed_buf, 0, first_line_end);
                sink.push_span(&mut obuf, 1, 1 + prefix_len, open_meta);
                sink.remap_indented(
                    &trimmed_buf,
                    body,
                    prefix_len,
                    true,
                    1 + prefix_len,
                    &mut obuf,
                );
            }
            (formatted, obuf)
        })
        .collect();

    let (joined, jbuf) = join_blocks_tracked(&contents, sink);
    wrap_list(&joined, &jbuf, parent_tag, sink)
}

fn wrap_list<S: TrackSink>(
    content: &str,
    content_buf: &S::Buf,
    parent_tag: Option<TagKind>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    let lead = content.len() - content.trim_start_matches('\n').len();
    let trimmed = content.trim_matches('\n');
    if trimmed.is_empty() {
        return None;
    }
    let prefix_len = if parent_tag == Some(TagKind::Li) {
        1
    } else {
        2
    };
    let out = if prefix_len == 1 {
        format!("\n{trimmed}\n")
    } else {
        format!("\n\n{trimmed}\n\n")
    };
    let mut obuf = sink.new_buf();
    sink.append_shifted(
        &mut obuf,
        content_buf,
        lead,
        lead + trimmed.len(),
        prefix_len,
    );
    Some((out, obuf))
}

pub(super) fn render_li<'a, S: TrackSink>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(node, &mut inner, &mut ibuf, deferred, child_ctx, true, sink);
    let trimmed = trim_start_document_whitespace(&inner);
    let lead = inner.len() - trimmed.len();
    if parent_tag == Some(TagKind::Ol) {
        let mut obuf = sink.new_buf();
        sink.append_shifted(&mut obuf, &ibuf, lead, inner.len(), 1);
        (format!("\n{trimmed}\n"), obuf)
    } else {
        let indented = indent_text_except_first_line(trimmed, 2, true);
        let mut obuf = sink.new_buf();
        if sink.is_tracked() {
            let mut trimmed_buf = sink.new_buf();
            sink.append_shifted(&mut trimmed_buf, &ibuf, lead, inner.len(), 0);
            let first_line_end = trimmed.find('\n').unwrap_or(trimmed.len());
            let open_meta =
                sink.inherit_page_in(child_ctx.inherited_meta, &trimmed_buf, 0, first_line_end);
            sink.push_span(&mut obuf, 1, 3, open_meta);
            sink.remap_indented(&trimmed_buf, trimmed, 2, true, 3, &mut obuf);
        }
        (format!("\n- {indented}"), obuf)
    }
}

pub(super) fn render_blockquote<'a, S: TrackSink>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(node, &mut inner, &mut ibuf, deferred, child_ctx, true, sink);
    let after_nl = inner.trim_start_matches('\n');
    let lead = inner.len() - after_nl.len();
    let content = trim_end_document_whitespace(after_nl);
    let mut out = String::with_capacity(content.len() + 16);
    out.push_str("\n\n");
    for (idx, line) in content.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("> ");
        out.push_str(line);
    }
    out.push_str("\n\n");
    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let mut cbuf = sink.new_buf();
        sink.append_shifted(&mut cbuf, &ibuf, lead, lead + content.len(), 0);
        sink.remap_blockquote(&cbuf, content, 2, &mut obuf);
    }
    (out, obuf)
}

pub(super) fn render_emphasis<'a, S: TrackSink>(
    node: NodeRef<'a>,
    marker: &str,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(
        node, &mut inner, &mut ibuf, deferred, child_ctx, false, sink,
    );
    format_emphasis_tracked(&inner, &ibuf, marker, child_ctx.inherited_meta, sink)
}

pub(super) fn format_emphasis_tracked<S: TrackSink>(
    content: &str,
    content_buf: &S::Buf,
    marker: &str,
    node_meta: Option<NodeMeta>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    if content.is_empty() {
        return None;
    }
    let (after_lead, leading) = strip_leading_whitespace(content);
    let (trimmed, trailing) = strip_trailing_whitespace(after_lead);
    if trimmed.is_empty() {
        return None;
    }
    let lead_len = leading.map_or(0, str::len);
    let trail_len = trailing.map_or(0, str::len);
    let mut out = String::with_capacity(lead_len + marker.len() * 2 + trimmed.len() + trail_len);
    if let Some(lead) = leading {
        out.push_str(lead);
    }
    out.push_str(marker);
    out.push_str(trimmed);
    out.push_str(marker);
    if let Some(trail) = trailing {
        out.push_str(trail);
    }
    let mut obuf = sink.new_buf();
    if sink.is_tracked() {
        let open_meta =
            sink.inherit_page_in(node_meta, content_buf, lead_len, lead_len + trimmed.len());
        if lead_len > 0 {
            sink.append_shifted(&mut obuf, content_buf, 0, lead_len, 0);
        }
        sink.push_span(&mut obuf, lead_len, lead_len + marker.len(), open_meta);
        let body_start = lead_len + marker.len();
        sink.append_shifted(
            &mut obuf,
            content_buf,
            lead_len,
            lead_len + trimmed.len(),
            body_start,
        );
        let close_start = body_start + trimmed.len();
        let end_meta = sink.max_ord(&obuf, open_meta);
        sink.push_span(&mut obuf, close_start, close_start + marker.len(), end_meta);
        if trail_len > 0 {
            sink.append_shifted(
                &mut obuf,
                content_buf,
                lead_len + trimmed.len(),
                content.len(),
                close_start + marker.len(),
            );
        }
    }
    Some((out, obuf))
}

pub(super) fn math_span_delimiter(node: NodeRef<'_>) -> Option<&'static str> {
    node.query(|n| {
        let PageData::Element(el) = &n.data else {
            return None;
        };
        if el.attrs.len() != 1 || el.attrs[0].name.local.as_ref() != "class" {
            return None;
        }
        match el.attrs[0].value.as_ref() {
            "math math-inline" => Some("$"),
            "math math-display" => Some("$$"),
            _ => None,
        }
    })
    .flatten()
}

pub(super) fn format_math_span_tracked<S: TrackSink>(
    delim: &str,
    raw_text: &str,
    segments: &[(usize, Option<NodeMeta>)],
    node_meta: Option<NodeMeta>,
    end_node: NodeRef<'_>,
    sink: &S,
) -> (String, S::Buf) {
    let mut out = String::with_capacity(delim.len() * 2 + raw_text.len());
    out.push_str(delim);
    out.push_str(raw_text);
    out.push_str(delim);

    let mut mbuf = sink.new_buf();
    if sink.is_tracked() {
        let delim_len = delim.len();
        let open_meta = sink.inherit_page_segments(node_meta, segments);
        sink.push_span(&mut mbuf, 0, delim_len, open_meta);
        if segments.is_empty() {
            sink.push_span(&mut mbuf, delim_len, delim_len + raw_text.len(), open_meta);
        } else {
            for (idx, &(seg_start, seg_meta)) in segments.iter().enumerate() {
                let seg_end = segments.get(idx + 1).map_or(raw_text.len(), |s| s.0);
                sink.push_span(
                    &mut mbuf,
                    delim_len + seg_start,
                    delim_len + seg_end,
                    seg_meta,
                );
            }
        }
        let close_start = delim_len + raw_text.len();
        let end_meta = sink.closing_meta(end_node, &mbuf, open_meta);
        sink.push_span(&mut mbuf, close_start, close_start + delim_len, end_meta);
    }
    (out, mbuf)
}

pub(super) fn render_span<'a, S: TrackSink>(
    node: NodeRef<'a>,
    is_pre: bool,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    if let Some(delim) = math_span_delimiter(node)
        && let Some(text) = single_text_child(node)
    {
        let mut segments = Vec::new();
        if sink.is_tracked()
            && let Some(tc) = node.first_child()
        {
            collect_text_segments(tc, 0, child_ctx.inherited_meta, sink, &mut segments);
        }
        return format_math_span_tracked(
            delim,
            &text,
            &segments,
            child_ctx.inherited_meta,
            node,
            sink,
        );
    }
    let mut inner = String::new();
    let mut ibuf = sink.new_buf();
    walk_element_children(
        node, &mut inner, &mut ibuf, deferred, child_ctx, false, sink,
    );
    if !is_pre {
        let lead = inner.len() - inner.trim_start_matches('\n').len();
        let end = inner.trim_end_matches('\n').len();
        trim_newlines(&mut inner);
        sink.trim_range(&mut ibuf, lead, end);
    }
    (inner, ibuf)
}
