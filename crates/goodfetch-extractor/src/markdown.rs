//! The Markdown converter (ADR 0007, ADR 0138): walks the page's parsed
//! `dom_query` tree directly to write GFM Markdown (ATX headings, `-`
//! bullets, fenced code blocks, and GFM tables) without copying the DOM into
//! an intermediate tree.
//!
//! Includes ADR 0007's three formatting guarantees: code in a `<pre>`
//! without a `<code>` element is a fenced code block, a table whose rows
//! start with a row header (`<th>` beside `<td>`) keeps every cell, and a
//! heading containing `<br>` stays on one line.
//!
//! Size: one concern, direct `dom_query` Markdown traversal and element
//! rendering (headings, blocks, lists, code, links, images, and GFM tables)
//! sharing one depth-bounded `WalkContext` state machine.

mod text;

#[cfg(test)]
mod tests;

use std::borrow::Cow;

use dom_query::{NodeData as PageData, NodeRef};

use self::text::{
    append_normalized_content, compress_whitespace, decimal_digits, escape_if_needed,
    escape_link_destination, escape_pre_text_if_needed, indent_text_except_first_line,
    inline_code_delimiter, is_plain_text, join_blocks, longest_run, process_anchor_title,
    strip_leading_whitespace, strip_trailing_document_whitespace, strip_trailing_whitespace,
    trim_document_whitespace, trim_end_document_whitespace, trim_newlines, trim_output_end,
    trim_output_end_spaces, trim_start_document_whitespace,
};

/// How deep the converter walks recursively before flattening deeper
/// descendants iteratively into their nearest ancestor that writes any
/// child: keeps recursion safely within a 2 MiB engine stack regardless of
/// how deeply a page nests elements.
const MAX_DEPTH: usize = 256;

/// The nodes `nodes` of a page's tree, in order, as Markdown, ending with
/// one newline; empty when they hold no text. They are written as the body
/// of a document of their own, as a parse of their HTML would hold them.
pub(crate) fn markdown<'a>(nodes: impl IntoIterator<Item = NodeRef<'a>>) -> String {
    let mut output = String::new();
    let mut deferred = Vec::new();
    let ctx = WalkContext {
        parent_tag: Some(TagKind::Body),
        depth: 0,
        is_pre: false,
        in_cell: false,
    };
    walk_siblings(nodes, &mut output, &mut deferred, ctx, true);
    if !deferred.is_empty() {
        walk_flattened(&deferred, &mut output, ctx, false);
    }
    trim_output_end(&mut output);
    trim_newlines(&mut output);
    if output.is_empty() {
        output
    } else {
        output.push('\n');
        output
    }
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

    /// Whether this element writes whatever child it holds: a table, a row
    /// group, and a row write only their rows and cells, so deeper nodes
    /// flattened past [`MAX_DEPTH`] must bubble up to an ancestor that keeps
    /// arbitrary children.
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
}

fn tag_of(node: NodeRef<'_>) -> Option<TagKind> {
    node.query(|n| match &n.data {
        PageData::Element(el) => Some(TagKind::from_name(el.name.local.as_ref())),
        _ => None,
    })
    .flatten()
}

fn walk_siblings<'a>(
    nodes: impl IntoIterator<Item = NodeRef<'a>>,
    output: &mut String,
    deferred: &mut Vec<NodeRef<'a>>,
    ctx: WalkContext,
    is_parent_block: bool,
) {
    let mut trim_leading_spaces = !ctx.is_pre && is_parent_block;
    let mut iter = nodes.into_iter().peekable();

    while let Some(child) = iter.next() {
        if child.is_text() {
            let output_len = output.len();
            if iter.peek().is_some_and(NodeRef::is_text) {
                let mut combined = String::new();
                append_text_node(child, &mut combined);
                while let Some(next) = iter.next_if(NodeRef::is_text) {
                    append_text_node(next, &mut combined);
                }
                write_text(&combined, output, ctx, trim_leading_spaces);
            } else {
                write_text_node(child, output, ctx, trim_leading_spaces);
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
            while let Some(next) = iter.next_if(|next| can_combine_inline(child, *next)) {
                if let Some(next_text) = single_text_child(next) {
                    combined.push_str(&next_text);
                }
            }
            render_combined_inline(child, kind, &combined, output, ctx);
        } else {
            walk_element(child, kind, output, deferred, ctx);
        }

        if ctx.parent_tag.is_none_or(TagKind::writes_any_child) && !deferred.is_empty() {
            let drained = std::mem::take(deferred);
            walk_flattened(&drained, output, ctx, false);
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

fn write_text_node(
    node: NodeRef<'_>,
    output: &mut String,
    ctx: WalkContext,
    trim_leading_spaces: bool,
) {
    let _ = node.query(|n| {
        if let PageData::Text { contents } = &n.data {
            write_text(contents, output, ctx, trim_leading_spaces);
        }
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

fn render_combined_inline(
    node: NodeRef<'_>,
    kind: TagKind,
    combined_text: &str,
    output: &mut String,
    ctx: WalkContext,
) {
    let child_ctx = WalkContext {
        parent_tag: Some(kind),
        depth: ctx.depth + 1,
        is_pre: ctx.is_pre || kind == TagKind::Code,
        in_cell: ctx.in_cell,
    };
    let mut inner = String::new();
    write_text(combined_text, &mut inner, child_ctx, false);
    match kind {
        TagKind::Strong => {
            if let Some(rendered) = format_emphasis(&inner, "**") {
                append_normalized_content(output, &rendered, ctx.is_pre);
            }
        }
        TagKind::Em => {
            if let Some(rendered) = format_emphasis(&inner, "*") {
                append_normalized_content(output, &rendered, ctx.is_pre);
            }
        }
        TagKind::Code => {
            let rendered = if ctx.parent_tag == Some(TagKind::Pre) {
                format_code_block_content(node, &inner)
            } else {
                format_inline_code(&inner)
            };
            append_normalized_content(output, &rendered, ctx.is_pre);
        }
        TagKind::Span => {
            if let Some(math) = math_span_text(node, combined_text) {
                append_normalized_content(output, &math, ctx.is_pre);
                return;
            }
            if !ctx.is_pre {
                trim_newlines(&mut inner);
            }
            append_normalized_content(output, &inner, ctx.is_pre);
        }
        _ => append_normalized_content(output, &inner, ctx.is_pre),
    }
}

fn walk_element<'a>(
    node: NodeRef<'a>,
    kind: TagKind,
    output: &mut String,
    deferred: &mut Vec<NodeRef<'a>>,
    ctx: WalkContext,
) {
    let depth = ctx.depth + 1;
    let at_limit = depth >= MAX_DEPTH;

    if at_limit && !kind.writes_any_child() {
        deferred.extend(node.children_it(false));
        return;
    }

    let child_ctx = WalkContext {
        parent_tag: Some(kind),
        depth,
        is_pre: ctx.is_pre || matches!(kind, TagKind::Pre | TagKind::Code),
        in_cell: ctx.in_cell || matches!(kind, TagKind::Td | TagKind::Th),
    };

    let mut local_deferred = Vec::new();
    let active_deferred: &mut Vec<NodeRef<'a>> = if kind.writes_any_child() {
        &mut local_deferred
    } else {
        deferred
    };

    let rendered = match kind {
        TagKind::Heading(level) => Some(render_heading(node, level, child_ctx, active_deferred)),
        TagKind::P
        | TagKind::Body
        | TagKind::BlockContainer
        | TagKind::Caption
        | TagKind::Thead
        | TagKind::Tbody
        | TagKind::Tfoot
        | TagKind::Tr
        | TagKind::Th
        | TagKind::Td => Some(render_block(node, child_ctx, active_deferred)),
        TagKind::Pre => render_pre(node, child_ctx, active_deferred),
        TagKind::Code => Some(render_code(
            node,
            ctx.parent_tag,
            child_ctx,
            active_deferred,
        )),
        TagKind::A => Some(render_anchor(node, child_ctx, active_deferred)),
        TagKind::Img => render_img(node),
        TagKind::Ul => render_ul(node, ctx.parent_tag, child_ctx, active_deferred),
        TagKind::Ol => render_ol(node, ctx.parent_tag, child_ctx, active_deferred),
        TagKind::Li => Some(render_li(node, ctx.parent_tag, child_ctx, active_deferred)),
        TagKind::Blockquote => Some(render_blockquote(node, child_ctx, active_deferred)),
        TagKind::Strong => render_emphasis(node, "**", child_ctx, active_deferred),
        TagKind::Em => render_emphasis(node, "*", child_ctx, active_deferred),
        TagKind::Br => Some("  \n".to_owned()),
        TagKind::Hr => Some("\n\n* * *\n\n".to_owned()),
        TagKind::Table => render_table(node, ctx.in_cell, child_ctx, active_deferred),
        TagKind::Span => Some(render_span(node, ctx.is_pre, child_ctx, active_deferred)),
        TagKind::OtherInline => {
            let mut inner = String::new();
            walk_element_children(node, &mut inner, active_deferred, child_ctx, false);
            Some(inner)
        }
    };

    if let Some(content) = rendered {
        append_normalized_content(output, &content, ctx.is_pre);
    }
    if !local_deferred.is_empty() {
        walk_flattened(&local_deferred, output, child_ctx, false);
    }
}

fn walk_element_children<'a>(
    node: NodeRef<'a>,
    output: &mut String,
    deferred: &mut Vec<NodeRef<'a>>,
    child_ctx: WalkContext,
    is_parent_block: bool,
) {
    if child_ctx.depth >= MAX_DEPTH {
        let children: Vec<NodeRef<'a>> = node.children_it(false).collect();
        walk_flattened(&children, output, child_ctx, is_parent_block);
    } else {
        walk_siblings(
            node.children_it(false),
            output,
            deferred,
            child_ctx,
            is_parent_block,
        );
    }
}

/// Iteratively walks nodes lying deeper than [`MAX_DEPTH`], emitting each
/// element empty followed by its children in document order so a 2 MiB
/// stack can convert arbitrarily deep trees without losing text.
fn walk_flattened<'a>(
    roots: &[NodeRef<'a>],
    output: &mut String,
    ctx: WalkContext,
    is_parent_block: bool,
) {
    let mut stack: Vec<NodeRef<'a>> = roots.iter().rev().copied().collect();
    let mut trim_leading_spaces = !ctx.is_pre && is_parent_block;
    let mut pending_text = String::new();

    while let Some(node) = stack.pop() {
        if node.is_text() {
            append_text_node(node, &mut pending_text);
            continue;
        }
        let Some(kind) = tag_of(node) else {
            continue;
        };

        if !pending_text.is_empty() {
            let output_len = output.len();
            write_text(&pending_text, output, ctx, trim_leading_spaces);
            pending_text.clear();
            if output.len() > output_len {
                trim_leading_spaces = false;
            }
        }

        let is_block = kind.is_block();
        if is_block {
            trim_output_end_spaces(output);
        }
        let output_len = output.len();
        if let Some(empty_rendered) = render_empty_element(node, kind, ctx) {
            append_normalized_content(output, &empty_rendered, ctx.is_pre);
        }
        if output.len() > output_len {
            trim_leading_spaces = is_block;
        }

        stack.extend(node.children_it(true));
    }

    if !pending_text.is_empty() {
        write_text(&pending_text, output, ctx, trim_leading_spaces);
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

fn render_block<'a>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, true);
    let content = inner.trim_matches('\n');
    let mut out = String::with_capacity(content.len() + 4);
    out.push_str("\n\n");
    out.push_str(content);
    out.push_str("\n\n");
    out
}

fn render_heading<'a>(
    node: NodeRef<'a>,
    level: u8,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, true);
    let content = trim_document_whitespace(&inner).trim_matches('\n');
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
    format!("\n\n{line}\n\n")
}

fn render_pre<'a>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> Option<String> {
    let one_code = node.first_child().is_some_and(|first| {
        first.next_sibling().is_none() && tag_of(first) == Some(TagKind::Code)
    });
    if one_code {
        return Some(render_block(node, child_ctx, deferred));
    }

    let mut raw = String::new();
    collect_raw_text(node, &mut raw);
    let text = raw.trim_end_matches('\n');
    if text.is_empty() {
        return None;
    }
    let fence = "`".repeat(longest_run(text, '`').max(2) + 1);
    Some(format!("\n\n{fence}\n{text}\n{fence}\n\n"))
}

fn collect_raw_text(root: NodeRef<'_>, text: &mut String) {
    let mut stack: Vec<NodeRef<'_>> = root.children_it(true).collect();
    while let Some(node) = stack.pop() {
        let _ = node.query(|n| {
            if let PageData::Text { contents } = &n.data {
                text.push_str(contents);
            }
        });
        if node.is_element() {
            stack.extend(node.children_it(true));
        }
    }
}

fn render_code<'a>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, false);
    if parent_tag == Some(TagKind::Pre) {
        format_code_block_content(node, &inner)
    } else {
        format_inline_code(&inner)
    }
}

fn format_code_block_content(node: NodeRef<'_>, content: &str) -> String {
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

fn format_inline_code(content: &str) -> String {
    let trimmed = trim_document_whitespace(content);
    let delimiter = inline_code_delimiter(trimmed);
    let needs_padding = trimmed.starts_with('`') || trimmed.ends_with('`');
    if needs_padding {
        format!("{delimiter} {trimmed} {delimiter}")
    } else {
        format!("{delimiter}{trimmed}{delimiter}")
    }
}

fn anchor_attrs(node: NodeRef<'_>) -> (Option<String>, Option<String>) {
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

fn render_anchor<'a>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    let (href, title) = anchor_attrs(node);
    let mut content = String::new();
    walk_element_children(node, &mut content, deferred, child_ctx, false);
    let Some(href) = href else {
        return content;
    };
    let title = title.map(|t| process_anchor_title(&t));
    let link = escape_link_destination(&href);
    build_inlined_anchor(&content, link.as_ref(), title.as_deref())
}

fn build_inlined_anchor(content: &str, link: &str, title: Option<&str>) -> String {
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

fn render_img(node: NodeRef<'_>) -> Option<String> {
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

fn render_ul<'a>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> Option<String> {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, true);
    wrap_list(&inner, parent_tag)
}

fn render_ol<'a>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> Option<String> {
    let start_idx: usize = node
        .query(|n| {
            let PageData::Element(el) = &n.data else {
                return 1;
            };
            el.attrs
                .iter()
                .find(|attr| attr.name.local.as_ref() == "start")
                .and_then(|attr| attr.value.parse::<i32>().ok())
                .map_or(1, |value| usize::try_from(value.max(1)).unwrap_or(1))
        })
        .unwrap_or(1);

    let mut items: Vec<(String, bool)> = Vec::new();
    let mut li_count = 0usize;

    if child_ctx.depth >= MAX_DEPTH {
        let mut inner = String::new();
        walk_element_children(node, &mut inner, deferred, child_ctx, true);
        return wrap_list(&inner, parent_tag);
    }

    for child in node.children_it(false) {
        let mut item_output = String::new();
        let child_kind = tag_of(child);
        if child.is_text() {
            write_text_node(child, &mut item_output, child_ctx, true);
            items.push((item_output, false));
        } else if let Some(kind) = child_kind {
            walk_element(child, kind, &mut item_output, deferred, child_ctx);
            if !deferred.is_empty() {
                let drained = std::mem::take(deferred);
                walk_flattened(&drained, &mut item_output, child_ctx, false);
            }
            let is_li = kind == TagKind::Li;
            if is_li {
                li_count += 1;
            }
            items.push((item_output, is_li));
        }
    }

    let highest_index = start_idx.saturating_add(li_count).saturating_sub(1);
    let max_digits = decimal_digits(highest_index);
    let mut curr_li_idx = start_idx.saturating_sub(1);

    let contents: Vec<String> = items
        .into_iter()
        .map(|(text, is_li)| {
            if !is_li {
                return text;
            }
            curr_li_idx += 1;
            let index_str = curr_li_idx.to_string();
            let spacing_len = 1 + max_digits.saturating_sub(index_str.len());
            let spacing = " ".repeat(spacing_len);
            let body = text.trim_start_matches('\n');
            let indented =
                indent_text_except_first_line(body, index_str.len() + 1 + spacing_len, true);
            format!("\n{index_str}.{spacing}{indented}")
        })
        .collect();

    let joined = join_blocks(&contents);
    wrap_list(&joined, parent_tag)
}

fn wrap_list(content: &str, parent_tag: Option<TagKind>) -> Option<String> {
    let trimmed = content.trim_matches('\n');
    if trimmed.is_empty() {
        return None;
    }
    if parent_tag == Some(TagKind::Li) {
        Some(format!("\n{trimmed}\n"))
    } else {
        Some(format!("\n\n{trimmed}\n\n"))
    }
}

fn render_li<'a>(
    node: NodeRef<'a>,
    parent_tag: Option<TagKind>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, true);
    let trimmed = trim_start_document_whitespace(&inner);
    if parent_tag == Some(TagKind::Ol) {
        format!("\n{trimmed}\n")
    } else {
        let indented = indent_text_except_first_line(trimmed, 2, true);
        format!("\n- {indented}")
    }
}

fn render_blockquote<'a>(
    node: NodeRef<'a>,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, true);
    let content = trim_end_document_whitespace(inner.trim_start_matches('\n'));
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
    out
}

fn render_emphasis<'a>(
    node: NodeRef<'a>,
    marker: &str,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> Option<String> {
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, false);
    format_emphasis(&inner, marker)
}

fn format_emphasis(content: &str, marker: &str) -> Option<String> {
    if content.is_empty() {
        return None;
    }
    let (content, leading) = strip_leading_whitespace(content);
    let (content, trailing) = strip_trailing_whitespace(content);
    if content.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(
        leading.map_or(0, str::len)
            + marker.len() * 2
            + content.len()
            + trailing.map_or(0, str::len),
    );
    if let Some(lead) = leading {
        out.push_str(lead);
    }
    out.push_str(marker);
    out.push_str(content);
    out.push_str(marker);
    if let Some(trail) = trailing {
        out.push_str(trail);
    }
    Some(out)
}

fn math_span_text(node: NodeRef<'_>, text: &str) -> Option<String> {
    node.query(|n| {
        let PageData::Element(el) = &n.data else {
            return None;
        };
        if el.attrs.len() != 1 || el.attrs[0].name.local.as_ref() != "class" {
            return None;
        }
        match el.attrs[0].value.as_ref() {
            "math math-inline" => Some(format!("${text}$")),
            "math math-display" => Some(format!("$${text}$$")),
            _ => None,
        }
    })
    .flatten()
}

fn render_span<'a>(
    node: NodeRef<'a>,
    is_pre: bool,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> String {
    if let Some(text) = single_text_child(node)
        && let Some(math) = math_span_text(node, &text)
    {
        return math;
    }
    let mut inner = String::new();
    walk_element_children(node, &mut inner, deferred, child_ctx, false);
    if !is_pre {
        trim_newlines(&mut inner);
    }
    inner
}

/// A `<table>` with headers: every row's cells in order, row headers
/// included, its first row (its `<thead>`'s when it has one) as the header
/// row GFM requires. A table with no header cell is a layout table, and a
/// table inside a cell cannot be a GFM table: both fall back to walking
/// their children as block content.
fn render_table<'a>(
    node: NodeRef<'a>,
    in_cell: bool,
    child_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> Option<String> {
    let remaining_depth = MAX_DEPTH.saturating_sub(child_ctx.depth);
    if in_cell || !has_header_cell(node, remaining_depth) {
        let mut fallback = String::new();
        walk_element_children(node, &mut fallback, deferred, child_ctx, true);
        return Some(fallback);
    }

    let mut caption = None;
    let mut head = Vec::new();
    let mut body = Vec::new();

    for child in node.children_it(false) {
        match tag_of(child) {
            Some(TagKind::Caption) => {
                caption = Some(table_cell_text(child, TagKind::Caption, child_ctx));
            }
            Some(TagKind::Thead) => {
                collect_table_rows(child, TagKind::Thead, child_ctx, deferred, &mut head);
            }
            Some(TagKind::Tbody) => {
                collect_table_rows(child, TagKind::Tbody, child_ctx, deferred, &mut body);
            }
            Some(TagKind::Tfoot) => {
                collect_table_rows(child, TagKind::Tfoot, child_ctx, deferred, &mut body);
            }
            Some(TagKind::Tr) => {
                let row = collect_table_cells(child, child_ctx, deferred);
                body.push(row);
            }
            _ => {}
        }
    }

    let mut rows = head.into_iter().chain(body).filter(|row| !row.is_empty());
    let header = rows.next()?;
    let rows: Vec<Vec<String>> = rows.collect();
    let columns = rows.iter().map(Vec::len).fold(header.len(), usize::max);

    let mut written = String::from("\n\n");
    if let Some(caption) = caption.filter(|c| !c.is_empty()) {
        written.push_str(&caption);
        written.push_str("\n\n");
    }
    push_row_line(&mut written, &header, columns);
    push_separator_line(&mut written, columns);
    for row in &rows {
        push_row_line(&mut written, row, columns);
    }
    written.push('\n');
    Some(written)
}

fn collect_table_rows<'a>(
    group: NodeRef<'a>,
    group_kind: TagKind,
    table_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
    rows: &mut Vec<Vec<String>>,
) {
    let group_depth = table_ctx.depth + 1;
    if group_depth >= MAX_DEPTH {
        deferred.extend(group.children_it(false));
        return;
    }
    let group_ctx = WalkContext {
        parent_tag: Some(group_kind),
        depth: group_depth,
        is_pre: table_ctx.is_pre,
        in_cell: table_ctx.in_cell,
    };
    for child in group.children_it(false) {
        if tag_of(child) == Some(TagKind::Tr) {
            rows.push(collect_table_cells(child, group_ctx, deferred));
        }
    }
}

fn collect_table_cells<'a>(
    row: NodeRef<'a>,
    parent_ctx: WalkContext,
    deferred: &mut Vec<NodeRef<'a>>,
) -> Vec<String> {
    let row_depth = parent_ctx.depth + 1;
    if row_depth >= MAX_DEPTH {
        deferred.extend(row.children_it(false));
        return Vec::new();
    }
    let row_ctx = WalkContext {
        parent_tag: Some(TagKind::Tr),
        depth: row_depth,
        is_pre: parent_ctx.is_pre,
        in_cell: parent_ctx.in_cell,
    };
    let mut cells = Vec::new();
    for cell in row.children_it(false) {
        if let Some(kind @ (TagKind::Th | TagKind::Td)) = tag_of(cell) {
            cells.push(table_cell_text(cell, kind, row_ctx));
        }
    }
    cells
}

fn table_cell_text(cell: NodeRef<'_>, kind: TagKind, parent_ctx: WalkContext) -> String {
    let cell_ctx = WalkContext {
        parent_tag: Some(kind),
        depth: parent_ctx.depth + 1,
        is_pre: parent_ctx.is_pre,
        in_cell: matches!(kind, TagKind::Th | TagKind::Td) || parent_ctx.in_cell,
    };
    let mut local_deferred = Vec::new();
    let mut content = String::new();
    walk_element_children(cell, &mut content, &mut local_deferred, cell_ctx, true);
    if !local_deferred.is_empty() {
        walk_flattened(&local_deferred, &mut content, cell_ctx, false);
    }
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

fn push_row_line(out: &mut String, cells: &[String], columns: usize) {
    out.push('|');
    for column in 0..columns {
        out.push(' ');
        if let Some(cell) = cells.get(column) {
            out.push_str(cell);
        }
        out.push_str(" |");
    }
    out.push('\n');
}

fn push_separator_line(out: &mut String, columns: usize) {
    out.push('|');
    for _ in 0..columns {
        out.push_str(" --- |");
    }
    out.push('\n');
}

/// Whether `table` has a `<th>` or `<thead>` of its own within the depth
/// budget, outside any nested `<table>`.
fn has_header_cell(table: NodeRef<'_>, remaining_depth: usize) -> bool {
    if remaining_depth == 0 {
        return false;
    }
    let mut stack: Vec<(NodeRef<'_>, usize)> = table
        .children_it(true)
        .map(|child| (child, remaining_depth - 1))
        .collect();
    while let Some((node, rem)) = stack.pop() {
        match tag_of(node) {
            Some(TagKind::Thead | TagKind::Th) => return true,
            Some(TagKind::Table) => {}
            Some(_) if rem > 0 => {
                stack.extend(node.children_it(true).map(|child| (child, rem - 1)));
            }
            _ => {}
        }
    }
    false
}
