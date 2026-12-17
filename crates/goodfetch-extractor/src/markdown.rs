//! The Markdown converter (ADR 0007, ADR 0138): walks the page's parsed
//! `dom_query` tree directly to write GFM Markdown (ATX headings, `-`
//! bullets, fenced code blocks, and GFM tables) without copying the DOM into
//! an intermediate tree.
//!
//! Includes ADR 0007's three formatting guarantees: code in a `<pre>`
//! without a `<code>` element is a fenced code block, a table whose rows
//! start with a row header (`<th>` beside `<td>`) keeps every cell, and a
//! heading containing `<br>` stays on one line.

mod elements;
mod finalize;
mod table;
mod text;
mod track;

#[cfg(test)]
mod tests;

use std::borrow::Cow;

use dom_query::{NodeData as PageData, NodeRef};

use self::elements::{
    anchor_attrs, build_inlined_anchor, format_code_block_content,
    format_code_block_content_tracked, format_emphasis_tracked, format_inline_code_tracked,
    format_math_span_tracked, math_span_delimiter, render_anchor, render_block, render_blockquote,
    render_code, render_emphasis, render_heading, render_img, render_li, render_ol, render_pre,
    render_span, render_ul,
};
use self::finalize::finalize_canonical_extraction;
use self::table::render_table;
use self::text::{
    compress_whitespace, escape_if_needed, escape_link_destination, escape_pre_text_if_needed,
    is_plain_text, process_anchor_title, trim_newlines, trim_output_end, trim_output_end_spaces,
};
use self::track::{NoTrack, SpanTrack, TrackSink, append_normalized_tracked};
use crate::passages::{CanonicalExtraction, DomMarkerMap, NodeMeta};

/// How deep the converter walks recursively before flattening deeper
/// descendants iteratively into their nearest ancestor that writes any
/// child: keeps recursion safely within a 2 MiB engine stack regardless of
/// how deeply a page nests elements.
const MAX_DEPTH: usize = 256;

/// The nodes `nodes` of a page's tree, in order, as Markdown, ending with
/// one newline; empty when they hold no text. They are written as the body
/// of a document of their own, as a parse of their HTML would hold them.
pub(crate) fn markdown<'a>(nodes: impl IntoIterator<Item = NodeRef<'a>>) -> String {
    render_nodes(nodes, &NoTrack).0
}

/// Like [`markdown`], additionally recording exact UTF-8 byte spans for every
/// surviving DOM node in `markers` and placing zero-width unavailable
/// boundaries in document order without post-hoc string scanning.
pub(crate) fn markdown_with_markers<'a>(
    nodes: impl IntoIterator<Item = NodeRef<'a>>,
    markers: &DomMarkerMap,
) -> CanonicalExtraction {
    let sink = SpanTrack::new(markers);
    let (md, spans) = render_nodes(nodes, &sink);
    finalize_canonical_extraction(md, &spans, &markers.unavailable)
}

fn render_nodes<'a, S: TrackSink>(
    nodes: impl IntoIterator<Item = NodeRef<'a>>,
    sink: &S,
) -> (String, S::Buf) {
    let mut output = String::new();
    let mut buf = sink.new_buf();
    let mut deferred = Vec::new();
    let ctx = WalkContext {
        parent_tag: Some(TagKind::Body),
        depth: 0,
        is_pre: false,
        in_cell: false,
        inherited_meta: None,
    };
    walk_siblings(nodes, &mut output, &mut buf, &mut deferred, ctx, true, sink);
    if !deferred.is_empty() {
        walk_flattened(&deferred, &mut output, &mut buf, ctx, false, sink);
    }
    trim_output_end(&mut output);
    sink.truncate(&mut buf, output.len());
    let lead = output.len() - output.trim_start_matches('\n').len();
    let end = output.trim_end_matches('\n').len();
    trim_newlines(&mut output);
    sink.trim_range(&mut buf, lead, end);
    if !output.is_empty() {
        output.push('\n');
    }
    (output, buf)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagKind {
    Heading(u8),
    P,
    Pre,
    Code,
    A,
    Img,
    Ul,
    Ol,
    Li,
    Blockquote,
    Strong,
    Em,
    Br,
    Hr,
    Table,
    Thead,
    Tbody,
    Tfoot,
    Tr,
    Th,
    Td,
    Caption,
    Span,
    Body,
    BlockContainer,
    OtherInline,
}

impl TagKind {
    fn from_name(tag: &str) -> Self {
        match tag {
            "h1" => Self::Heading(1),
            "h2" => Self::Heading(2),
            "h3" => Self::Heading(3),
            "h4" => Self::Heading(4),
            "h5" => Self::Heading(5),
            "h6" => Self::Heading(6),
            "p" => Self::P,
            "pre" => Self::Pre,
            "code" => Self::Code,
            "a" => Self::A,
            "img" => Self::Img,
            "ul" => Self::Ul,
            "ol" => Self::Ol,
            "li" => Self::Li,
            "blockquote" => Self::Blockquote,
            "strong" | "b" => Self::Strong,
            "em" | "i" => Self::Em,
            "br" => Self::Br,
            "hr" => Self::Hr,
            "table" => Self::Table,
            "thead" => Self::Thead,
            "tbody" => Self::Tbody,
            "tfoot" => Self::Tfoot,
            "tr" => Self::Tr,
            "th" => Self::Th,
            "td" => Self::Td,
            "caption" => Self::Caption,
            "span" => Self::Span,
            "body" => Self::Body,
            "address" | "article" | "aside" | "base" | "basefont" | "center" | "col"
            | "colgroup" | "dd" | "details" | "dialog" | "dir" | "div" | "dl" | "dt"
            | "fieldset" | "figcaption" | "figure" | "footer" | "form" | "frame" | "frameset"
            | "head" | "header" | "html" | "iframe" | "legend" | "link" | "main" | "menu"
            | "menuitem" | "nav" | "noframes" | "optgroup" | "option" | "param" | "script"
            | "search" | "section" | "style" | "summary" | "textarea" | "title" | "track" => {
                Self::BlockContainer
            }
            _ => Self::OtherInline,
        }
    }

    fn is_block(self) -> bool {
        !matches!(
            self,
            Self::Code
                | Self::A
                | Self::Img
                | Self::Strong
                | Self::Em
                | Self::Br
                | Self::Span
                | Self::OtherInline
        )
    }

    fn writes_any_child(self) -> bool {
        !matches!(
            self,
            Self::Table | Self::Thead | Self::Tbody | Self::Tfoot | Self::Tr
        )
    }
}

#[derive(Clone, Copy)]
struct WalkContext {
    parent_tag: Option<TagKind>,
    depth: usize,
    is_pre: bool,
    in_cell: bool,
    inherited_meta: Option<NodeMeta>,
}

fn tag_of(node: NodeRef<'_>) -> Option<TagKind> {
    node.query(|n| match &n.data {
        PageData::Element(el) => Some(TagKind::from_name(el.name.local.as_ref())),
        _ => None,
    })
    .flatten()
}

fn collect_text_segments<S: TrackSink>(
    node: NodeRef<'_>,
    base_offset: usize,
    inherited: Option<NodeMeta>,
    sink: &S,
    segments: &mut Vec<(usize, Option<NodeMeta>)>,
) {
    segments.push((base_offset, sink.resolve_meta(node, inherited)));
    if let Some(splits) = sink.node_splits(node) {
        for split in splits {
            segments.push((
                base_offset + split.raw_byte_offset,
                Some(NodeMeta {
                    ord: split.right_ord,
                    page: split.right_page,
                }),
            ));
        }
    }
}

fn walk_siblings<'a, S: TrackSink>(
    nodes: impl IntoIterator<Item = NodeRef<'a>>,
    output: &mut String,
    buf: &mut S::Buf,
    deferred: &mut Vec<NodeRef<'a>>,
    ctx: WalkContext,
    is_parent_block: bool,
    sink: &S,
) {
    let mut trim_leading_spaces = !ctx.is_pre && is_parent_block;
    let mut iter = nodes.into_iter().peekable();

    while let Some(child) = iter.next() {
        if child.is_text() {
            let output_len = output.len();
            if iter.peek().is_some_and(NodeRef::is_text) {
                let mut combined = String::new();
                let mut segments = Vec::new();
                if sink.is_tracked() {
                    collect_text_segments(child, 0, ctx.inherited_meta, sink, &mut segments);
                }
                append_text_node(child, &mut combined);
                while let Some(next) = iter.next_if(NodeRef::is_text) {
                    if sink.is_tracked() {
                        collect_text_segments(
                            next,
                            combined.len(),
                            ctx.inherited_meta,
                            sink,
                            &mut segments,
                        );
                    }
                    append_text_node(next, &mut combined);
                }
                if sink.is_tracked() {
                    sink.write_text_segments(
                        &combined,
                        &segments,
                        output,
                        buf,
                        ctx.is_pre,
                        ctx.parent_tag == Some(TagKind::Pre),
                        trim_leading_spaces,
                    );
                } else {
                    write_text(&combined, output, ctx, trim_leading_spaces);
                }
            } else {
                write_text_node(child, output, buf, ctx, trim_leading_spaces, sink);
            }
            if output.len() > output_len {
                trim_leading_spaces = false;
            }
            continue;
        }

        let Some(kind) = tag_of(child) else {
            continue;
        };

        let is_block = kind.is_block();
        if is_block {
            trim_output_end_spaces(output);
            sink.truncate(buf, output.len());
        }

        let output_len = output.len();

        // Combine adjacent identical single-text inline elements (e.g.
        // `<em>a</em><i>b</i>` -> `*ab*`), matching htmd's inline merging
        // without mutating the parsed DOM.
        if !is_block
            && kind != TagKind::A
            && let Some(first_text) = single_text_child(child)
            && iter
                .peek()
                .is_some_and(|next| can_combine_inline(child, *next))
        {
            let mut combined = first_text;
            let mut segments = Vec::new();
            let mut last_node = child;
            if sink.is_tracked() {
                let el_meta = sink.resolve_meta(child, ctx.inherited_meta);
                if let Some(tc) = child.first_child() {
                    collect_text_segments(tc, 0, el_meta, sink, &mut segments);
                }
            }
            while let Some(next) = iter.next_if(|next| can_combine_inline(child, *next)) {
                if let Some(next_text) = single_text_child(next) {
                    last_node = next;
                    if sink.is_tracked() {
                        let el_meta = sink.resolve_meta(next, ctx.inherited_meta);
                        if let Some(tc) = next.first_child() {
                            collect_text_segments(tc, combined.len(), el_meta, sink, &mut segments);
                        }
                    }
                    combined.push_str(&next_text);
                }
            }
            render_combined_inline(
                child, last_node, kind, &combined, &segments, output, buf, ctx, sink,
            );
        } else {
            walk_element(child, kind, output, buf, deferred, ctx, sink);
        }

        if ctx.parent_tag.is_none_or(TagKind::writes_any_child) && !deferred.is_empty() {
            let drained = std::mem::take(deferred);
            walk_flattened(&drained, output, buf, ctx, false, sink);
        }

        if output.len() > output_len {
            trim_leading_spaces = is_block;
        }
    }
}

fn append_text_node(node: NodeRef<'_>, buf: &mut String) {
    let _ = node.query(|n| {
        if let PageData::Text { contents } = &n.data {
            buf.push_str(contents);
        }
    });
}

fn write_text_node<S: TrackSink>(
    node: NodeRef<'_>,
    output: &mut String,
    buf: &mut S::Buf,
    ctx: WalkContext,
    trim_leading_spaces: bool,
    sink: &S,
) {
    let _ = node.query(|n| {
        let PageData::Text { contents } = &n.data else {
            return;
        };
        if !sink.is_tracked() {
            write_text(contents, output, ctx, trim_leading_spaces);
            return;
        }
        if let Some(splits) = sink.node_splits(node)
            && !splits.is_empty()
        {
            let mut segments = Vec::with_capacity(splits.len() + 1);
            collect_text_segments(node, 0, ctx.inherited_meta, sink, &mut segments);
            sink.write_text_segments(
                contents,
                &segments,
                output,
                buf,
                ctx.is_pre,
                ctx.parent_tag == Some(TagKind::Pre),
                trim_leading_spaces,
            );
            return;
        }
        let before = output.len();
        write_text(contents, output, ctx, trim_leading_spaces);
        let meta = sink.resolve_meta(node, ctx.inherited_meta);
        sink.push_span(buf, before, output.len(), meta);
    });
}

fn write_text(text: &str, output: &mut String, ctx: WalkContext, trim_leading_spaces: bool) {
    if ctx.is_pre {
        if ctx.parent_tag == Some(TagKind::Pre) {
            output.push_str(escape_pre_text_if_needed(text).as_ref());
        } else {
            output.push_str(text);
        }
        return;
    }

    let last_ends_with_space = output.ends_with(' ');
    if is_plain_text(text) {
        let slice = if trim_leading_spaces || (text.starts_with(' ') && last_ends_with_space) {
            text.trim_start_matches(' ')
        } else {
            text
        };
        if !slice.is_empty() {
            output.push_str(slice);
        }
        return;
    }

    let escaped = escape_if_needed(Cow::Borrowed(text));
    let compressed = compress_whitespace(escaped.as_ref());
    let to_add = if trim_leading_spaces || (compressed.starts_with(' ') && last_ends_with_space) {
        compressed.trim_start_matches(' ')
    } else {
        compressed.as_ref()
    };
    if !to_add.is_empty() {
        output.push_str(to_add);
    }
}

fn single_text_child(node: NodeRef<'_>) -> Option<String> {
    let first = node.first_child()?;
    if first.next_sibling().is_some() {
        return None;
    }
    first
        .query(|n| match &n.data {
            PageData::Text { contents } => Some(contents.to_string()),
            _ => None,
        })
        .flatten()
}

fn can_combine_inline(first: NodeRef<'_>, second: NodeRef<'_>) -> bool {
    let Some(first_child) = second.first_child() else {
        return false;
    };
    if first_child.next_sibling().is_some() || !first_child.is_text() {
        return false;
    }
    first
        .query(|n1| {
            second
                .query(|n2| {
                    let (PageData::Element(e1), PageData::Element(e2)) = (&n1.data, &n2.data)
                    else {
                        return false;
                    };
                    let l1 = e1.name.local.as_ref();
                    let l2 = e2.name.local.as_ref();
                    let same_tag = e1.name == e2.name
                        || matches!(
                            (l1, l2),
                            ("i", "em") | ("em", "i") | ("b", "strong") | ("strong", "b")
                        );
                    same_tag
                        && e1.template_contents.is_none()
                        && e2.template_contents.is_none()
                        && e1.attrs == e2.attrs
                        && e1.mathml_annotation_xml_integration_point
                            == e2.mathml_annotation_xml_integration_point
                })
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal inline-merge helper mirroring walk_siblings state"
)]
fn render_combined_inline<S: TrackSink>(
    node: NodeRef<'_>,
    last_node: NodeRef<'_>,
    kind: TagKind,
    combined_text: &str,
    segments: &[(usize, Option<NodeMeta>)],
    output: &mut String,
    buf: &mut S::Buf,
    ctx: WalkContext,
    sink: &S,
) {
    let node_meta = sink.resolve_meta(node, ctx.inherited_meta);
    let child_ctx = WalkContext {
        parent_tag: Some(kind),
        depth: ctx.depth + 1,
        is_pre: ctx.is_pre || kind == TagKind::Code,
        in_cell: ctx.in_cell,
        inherited_meta: node_meta,
    };
    let mut inner = String::new();
    let mut inner_buf = sink.new_buf();
    if sink.is_tracked() {
        sink.write_text_segments(
            combined_text,
            segments,
            &mut inner,
            &mut inner_buf,
            child_ctx.is_pre,
            child_ctx.parent_tag == Some(TagKind::Pre),
            false,
        );
    } else {
        write_text(combined_text, &mut inner, child_ctx, false);
    }
    match kind {
        TagKind::Strong => {
            if let Some((rendered, rbuf)) =
                format_emphasis_tracked(&inner, &inner_buf, "**", node_meta, sink)
            {
                append_normalized_tracked(output, buf, &rendered, &rbuf, ctx.is_pre, sink);
            }
        }
        TagKind::Em => {
            if let Some((rendered, rbuf)) =
                format_emphasis_tracked(&inner, &inner_buf, "*", node_meta, sink)
            {
                append_normalized_tracked(output, buf, &rendered, &rbuf, ctx.is_pre, sink);
            }
        }
        TagKind::Code => {
            let (rendered, rbuf) = if ctx.parent_tag == Some(TagKind::Pre) {
                format_code_block_content_tracked(node, &inner, &inner_buf, node_meta, sink)
            } else {
                format_inline_code_tracked(&inner, &inner_buf, node_meta, sink)
            };
            append_normalized_tracked(output, buf, &rendered, &rbuf, ctx.is_pre, sink);
        }
        TagKind::Span => {
            if let Some(delim) = math_span_delimiter(node) {
                let (math, mbuf) = format_math_span_tracked(
                    delim,
                    combined_text,
                    segments,
                    node_meta,
                    last_node,
                    sink,
                );
                append_normalized_tracked(output, buf, &math, &mbuf, ctx.is_pre, sink);
                return;
            }
            if !ctx.is_pre {
                let lead = inner.len() - inner.trim_start_matches('\n').len();
                let end = inner.trim_end_matches('\n').len();
                trim_newlines(&mut inner);
                sink.trim_range(&mut inner_buf, lead, end);
            }
            append_normalized_tracked(output, buf, &inner, &inner_buf, ctx.is_pre, sink);
        }
        _ => append_normalized_tracked(output, buf, &inner, &inner_buf, ctx.is_pre, sink),
    }
}

fn walk_element<'a, S: TrackSink>(
    node: NodeRef<'a>,
    kind: TagKind,
    output: &mut String,
    buf: &mut S::Buf,
    deferred: &mut Vec<NodeRef<'a>>,
    ctx: WalkContext,
    sink: &S,
) {
    let depth = ctx.depth + 1;
    let at_limit = depth >= MAX_DEPTH;

    if at_limit && !kind.writes_any_child() {
        deferred.extend(node.children_it(false));
        return;
    }

    let node_meta = sink.resolve_meta(node, ctx.inherited_meta);
    let child_ctx = WalkContext {
        parent_tag: Some(kind),
        depth,
        is_pre: ctx.is_pre || matches!(kind, TagKind::Pre | TagKind::Code),
        in_cell: ctx.in_cell || matches!(kind, TagKind::Td | TagKind::Th),
        inherited_meta: node_meta,
    };

    let mut local_deferred = Vec::new();
    let active_deferred: &mut Vec<NodeRef<'a>> = if kind.writes_any_child() {
        &mut local_deferred
    } else {
        deferred
    };

    let rendered =
        render_element_kind(node, kind, ctx, child_ctx, node_meta, active_deferred, sink);

    if let Some((content, cbuf)) = rendered {
        append_normalized_tracked(output, buf, &content, &cbuf, ctx.is_pre, sink);
    }
    if !local_deferred.is_empty() {
        walk_flattened(&local_deferred, output, buf, child_ctx, false, sink);
    }
}

fn render_element_kind<'a, S: TrackSink>(
    node: NodeRef<'a>,
    kind: TagKind,
    ctx: WalkContext,
    child_ctx: WalkContext,
    node_meta: Option<NodeMeta>,
    active_deferred: &mut Vec<NodeRef<'a>>,
    sink: &S,
) -> Option<(String, S::Buf)> {
    match kind {
        TagKind::Heading(level) => Some(render_heading(
            node,
            level,
            child_ctx,
            active_deferred,
            sink,
        )),
        TagKind::P
        | TagKind::Body
        | TagKind::BlockContainer
        | TagKind::Caption
        | TagKind::Thead
        | TagKind::Tbody
        | TagKind::Tfoot
        | TagKind::Tr
        | TagKind::Th
        | TagKind::Td => Some(render_block(node, child_ctx, active_deferred, sink)),
        TagKind::Pre => render_pre(node, child_ctx, active_deferred, sink),
        TagKind::Code => Some(render_code(
            node,
            ctx.parent_tag,
            child_ctx,
            active_deferred,
            sink,
        )),
        TagKind::A => Some(render_anchor(node, child_ctx, active_deferred, sink)),
        TagKind::Img => render_img(node).map(|s| {
            let mut img_buf = sink.new_buf();
            sink.push_span(&mut img_buf, 0, s.len(), node_meta);
            (s, img_buf)
        }),
        TagKind::Ul => render_ul(node, ctx.parent_tag, child_ctx, active_deferred, sink),
        TagKind::Ol => render_ol(node, ctx.parent_tag, child_ctx, active_deferred, sink),
        TagKind::Li => Some(render_li(
            node,
            ctx.parent_tag,
            child_ctx,
            active_deferred,
            sink,
        )),
        TagKind::Blockquote => Some(render_blockquote(node, child_ctx, active_deferred, sink)),
        TagKind::Strong => render_emphasis(node, "**", child_ctx, active_deferred, sink),
        TagKind::Em => render_emphasis(node, "*", child_ctx, active_deferred, sink),
        TagKind::Br => {
            let mut break_buf = sink.new_buf();
            sink.push_span(&mut break_buf, 0, 2, node_meta);
            Some(("  \n".to_owned(), break_buf))
        }
        TagKind::Hr => {
            let mut hr_buf = sink.new_buf();
            sink.push_span(&mut hr_buf, 2, 7, node_meta);
            Some(("\n\n* * *\n\n".to_owned(), hr_buf))
        }
        TagKind::Table => render_table(node, ctx.in_cell, child_ctx, active_deferred, sink),
        TagKind::Span => Some(render_span(
            node,
            ctx.is_pre,
            child_ctx,
            active_deferred,
            sink,
        )),
        TagKind::OtherInline => {
            let mut inner = String::new();
            let mut inline_buf = sink.new_buf();
            walk_element_children(
                node,
                &mut inner,
                &mut inline_buf,
                active_deferred,
                child_ctx,
                false,
                sink,
            );
            Some((inner, inline_buf))
        }
    }
}

fn walk_element_children<'a, S: TrackSink>(
    node: NodeRef<'a>,
    output: &mut String,
    buf: &mut S::Buf,
    deferred: &mut Vec<NodeRef<'a>>,
    child_ctx: WalkContext,
    is_parent_block: bool,
    sink: &S,
) {
    if child_ctx.depth >= MAX_DEPTH {
        let children: Vec<NodeRef<'a>> = node.children_it(false).collect();
        walk_flattened(&children, output, buf, child_ctx, is_parent_block, sink);
    } else {
        walk_siblings(
            node.children_it(false),
            output,
            buf,
            deferred,
            child_ctx,
            is_parent_block,
            sink,
        );
    }
}

/// Iteratively walks nodes lying deeper than [`MAX_DEPTH`], emitting each
/// element empty followed by its children in document order so a 2 MiB
/// stack can convert arbitrarily deep trees without losing text.
fn walk_flattened<'a, S: TrackSink>(
    roots: &[NodeRef<'a>],
    output: &mut String,
    buf: &mut S::Buf,
    ctx: WalkContext,
    is_parent_block: bool,
    sink: &S,
) {
    let mut stack: Vec<NodeRef<'a>> = roots.iter().rev().copied().collect();
    let mut trim_leading_spaces = !ctx.is_pre && is_parent_block;
    let mut pending_text = String::new();
    let mut pending_segments: Vec<(usize, Option<NodeMeta>)> = Vec::new();

    while let Some(node) = stack.pop() {
        if node.is_text() {
            if sink.is_tracked() {
                collect_text_segments(
                    node,
                    pending_text.len(),
                    ctx.inherited_meta,
                    sink,
                    &mut pending_segments,
                );
            }
            append_text_node(node, &mut pending_text);
            continue;
        }
        let Some(kind) = tag_of(node) else {
            continue;
        };

        if !pending_text.is_empty() {
            let output_len = output.len();
            if sink.is_tracked() {
                sink.write_text_segments(
                    &pending_text,
                    &pending_segments,
                    output,
                    buf,
                    ctx.is_pre,
                    ctx.parent_tag == Some(TagKind::Pre),
                    trim_leading_spaces,
                );
                pending_segments.clear();
            } else {
                write_text(&pending_text, output, ctx, trim_leading_spaces);
            }
            pending_text.clear();
            if output.len() > output_len {
                trim_leading_spaces = false;
            }
        }

        let is_block = kind.is_block();
        if is_block {
            trim_output_end_spaces(output);
            sink.truncate(buf, output.len());
        }
        let output_len = output.len();
        if let Some(empty_rendered) = render_empty_element(node, kind, ctx) {
            let mut ebuf = sink.new_buf();
            if sink.is_tracked() {
                let trimmed = empty_rendered.trim_matches('\n');
                if !trimmed.is_empty() {
                    let lead = empty_rendered.len() - empty_rendered.trim_start_matches('\n').len();
                    let meta = sink.resolve_meta(node, ctx.inherited_meta);
                    sink.push_span(&mut ebuf, lead, lead + trimmed.len(), meta);
                }
            }
            append_normalized_tracked(output, buf, &empty_rendered, &ebuf, ctx.is_pre, sink);
        }
        if output.len() > output_len {
            trim_leading_spaces = is_block;
        }

        stack.extend(node.children_it(true));
    }

    if !pending_text.is_empty() {
        if sink.is_tracked() {
            sink.write_text_segments(
                &pending_text,
                &pending_segments,
                output,
                buf,
                ctx.is_pre,
                ctx.parent_tag == Some(TagKind::Pre),
                trim_leading_spaces,
            );
        } else {
            write_text(&pending_text, output, ctx, trim_leading_spaces);
        }
    }
}

fn render_empty_element(node: NodeRef<'_>, kind: TagKind, ctx: WalkContext) -> Option<String> {
    match kind {
        TagKind::Heading(level) => Some(format!("\n\n{} \n\n", "#".repeat(usize::from(level)))),
        TagKind::P
        | TagKind::Body
        | TagKind::BlockContainer
        | TagKind::Caption
        | TagKind::Thead
        | TagKind::Tbody
        | TagKind::Tfoot
        | TagKind::Tr
        | TagKind::Th
        | TagKind::Td
        | TagKind::Blockquote => Some("\n\n\n\n".to_owned()),
        TagKind::Br => Some("  \n".to_owned()),
        TagKind::Hr => Some("\n\n* * *\n\n".to_owned()),
        TagKind::Img => render_img(node),
        TagKind::A => {
            let (href, title) = anchor_attrs(node);
            href.map(|href| {
                let title = title.map(|t| process_anchor_title(&t));
                let link = escape_link_destination(&href);
                build_inlined_anchor("", link.as_ref(), title.as_deref())
            })
        }
        TagKind::Code => {
            if ctx.parent_tag == Some(TagKind::Pre) {
                Some(format_code_block_content(node, ""))
            } else {
                Some("``".to_owned())
            }
        }
        TagKind::Li => {
            if ctx.parent_tag == Some(TagKind::Ol) {
                Some("\n\n".to_owned())
            } else {
                Some("\n- ".to_owned())
            }
        }
        TagKind::Pre
        | TagKind::Ul
        | TagKind::Ol
        | TagKind::Strong
        | TagKind::Em
        | TagKind::Table
        | TagKind::Span
        | TagKind::OtherInline => None,
    }
}
