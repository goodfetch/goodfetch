//! WHATWG HTML5 DOM sanitizer (`html5ever` / `dom_query`) for `DocumentKind::Html` (#4867).
//!
//! Parses retained HTML through the workspace's depth-bounded `CountedWork::parse_html`,
//! resolves `<base href>`, walks the DOM (including `<template>` contents) to strip
//! active/comment/PI/DSD vectors and rewrite resource links, neutralizes raw `<` in
//! HTML `<style>` text so serialization via `HtmlSerializer` is reparse-idempotent,
//! and prepends an inert favicon `<link>` in top-level `<head>`.

use std::sync::Arc;

use dom_query::{NodeData, NodeId, NodeRef, Tree};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::foxhound::static_export::{StaticMissingReason, StaticResourceKind};
use html5ever::{QualName, local_name, ns};

use super::super::BuildFailure;
use super::super::namespace::{Namespace, resolve_url};
use super::markup::{
    SVG_PRESENTATION_URL_ATTRS, extract_meta_refresh_url, is_dangerous_scheme, is_object_element,
    is_smil_element, is_universal_dropped_attr, neutralize_html_style_lt, normalized_scheme,
    xml_local_name,
};
use super::{HtmlSanitizer, MissingCollector, RefOutcome, RewriteContext};

/// Sanitizes and rewrites one HTML document (`DocumentKind::Html`).
pub(super) fn rewrite_html_document(
    sanitizer: &HtmlSanitizer,
    input: &[u8],
    doc_url: &str,
    local_path: &str,
    ns: &Arc<Namespace>,
    missing: &mut MissingCollector,
    depth: usize,
) -> Result<Vec<u8>, BuildFailure> {
    let html_str = String::from_utf8_lossy(input);
    let doc = parse_html_for_export(sanitizer.work(), &html_str);
    let effective_base = find_first_html_base_href(doc.root())
        .and_then(|href| resolve_url(doc_url, &href))
        .map_or_else(|| doc_url.to_owned(), |(resolved, _)| resolved);

    let mut ctx = RewriteContext {
        effective_base,
        local_path,
        ns,
        missing,
        sanitizer,
        depth,
    };

    sanitize_children(doc.root(), &doc.tree, &mut ctx)?;

    if depth == 0
        && let Some(head) = doc.head()
    {
        let icon = doc.tree.new_element("link");
        icon.set_attr("rel", "icon");
        icon.set_attr("href", "data:,");
        head.prepend_child(&icon);
    }

    let serialized = doc.try_html().ok_or_else(|| {
        BuildFailure::Unreadable(format!("could not serialize sanitized `{local_path}`"))
    })?;
    Ok(serialized.as_bytes().to_vec())
}

#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: static export sanitizes retained HTML outside Page analysis"
)]
fn parse_html_for_export(work: &CountedWork, html: &str) -> ParsedHtml {
    work.parse_html(Row::PageParses, html)
}

/// Finds the first `ns!(html)` `<base href="...">` in pre-order outside
/// `<template>`, `<svg>`, and `<math>`.
fn find_first_html_base_href(root: NodeRef<'_>) -> Option<String> {
    let mut stack = Vec::new();
    push_children_reversed(root, &mut stack);
    while let Some(node) = stack.pop() {
        let decision = node.query(|tn| match &tn.data {
            NodeData::Element(el) => {
                if el.name.ns != ns!(html) || el.name.local == local_name!("template") {
                    BaseScan::Skip
                } else if el.name.local == local_name!("base") {
                    let href = el
                        .attrs
                        .iter()
                        .find(|a| a.name.ns == ns!() && a.name.local == local_name!("href"))
                        .map(|a| a.value.to_string())
                        .filter(|v| !v.trim().is_empty());
                    href.map_or(BaseScan::Descend, BaseScan::Found)
                } else {
                    BaseScan::Descend
                }
            }
            NodeData::Document | NodeData::Fragment => BaseScan::Descend,
            _ => BaseScan::Skip,
        });
        match decision {
            Some(BaseScan::Found(href)) => return Some(href),
            Some(BaseScan::Descend) => push_children_reversed(node, &mut stack),
            Some(BaseScan::Skip) | None => {}
        }
    }
    None
}

enum BaseScan {
    Found(String),
    Descend,
    Skip,
}

fn push_children_reversed<'a>(parent: NodeRef<'a>, stack: &mut Vec<NodeRef<'a>>) {
    let mut child = parent.last_child();
    while let Some(c) = child {
        stack.push(c);
        child = c.prev_sibling();
    }
}

fn sanitize_children(
    parent: NodeRef<'_>,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) -> Result<(), BuildFailure> {
    let mut cursor = parent.first_child();
    while let Some(node) = cursor {
        // Snapshot next sibling before removing `node` or inserting a missing badge after it.
        let next = node.next_sibling();
        sanitize_node(node, tree, ctx)?;
        cursor = next;
    }
    Ok(())
}

enum NodeKind {
    Remove,
    Skip,
    Element(QualName, Option<NodeId>),
    Container,
}

fn sanitize_node(
    node: NodeRef<'_>,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) -> Result<(), BuildFailure> {
    let kind = node.query(|tn| match &tn.data {
        NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => NodeKind::Remove,
        NodeData::Element(el) => NodeKind::Element(el.name.clone(), el.template_contents),
        NodeData::Document | NodeData::Fragment => NodeKind::Container,
        NodeData::Text { .. } | NodeData::Doctype { .. } => NodeKind::Skip,
    });

    match kind {
        Some(NodeKind::Remove) => {
            node.remove_from_parent();
        }
        Some(NodeKind::Container) => {
            sanitize_children(node, tree, ctx)?;
        }
        Some(NodeKind::Element(name, template_contents)) => {
            sanitize_element(node, &name, template_contents, tree, ctx)?;
        }
        Some(NodeKind::Skip) | None => {}
    }
    Ok(())
}

fn sanitize_element(
    node: NodeRef<'_>,
    name: &QualName,
    template_contents: Option<NodeId>,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) -> Result<(), BuildFailure> {
    let local_lower = name.local.to_ascii_lowercase();
    let local = xml_local_name(&local_lower);

    if strip_blocked_element(node, name, local, ctx) {
        return Ok(());
    }

    strip_universal_attrs(node, ctx);

    if local == "style" {
        sanitize_style_element(node, name, tree, ctx);
        return Ok(());
    }

    if !rewrite_tag_specific(node, name, local, tree, ctx)? {
        return Ok(());
    }

    if let Some(bg_qname) = find_plain_attr_name(node, "background") {
        rewrite_or_strip_attr(
            node,
            &bg_qname,
            StaticResourceKind::Image,
            false,
            true,
            tree,
            ctx,
        );
    }

    if let Some(tpl_id) = template_contents {
        sanitize_children(tree.get_unchecked(&tpl_id), tree, ctx)?;
    }
    sanitize_children(node, tree, ctx)
}

fn strip_blocked_element(
    node: NodeRef<'_>,
    name: &QualName,
    local: &str,
    ctx: &mut RewriteContext<'_>,
) -> bool {
    match local {
        "base" | "noscript" | "noembed" | "noframes" | "xmp" | "plaintext" | "annotation-xml"
        | "handler" | "listener" => {
            node.remove_from_parent();
            true
        }
        "mglyph" | "malignmark" if name.ns == ns!(html) => {
            node.remove_from_parent();
            true
        }
        "script" => {
            let src = read_plain_attr(node, "src").or_else(|| {
                collect_href_attrs(node)
                    .into_iter()
                    .next()
                    .map(|(_, val)| val)
            });
            if let Some(raw) = src {
                ctx.record_resolved(
                    &raw,
                    StaticResourceKind::ScriptStripped,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            node.remove_from_parent();
            true
        }
        _ if is_object_element(local) => {
            let ref_attr = read_plain_attr(node, "data")
                .or_else(|| read_plain_attr(node, "src"))
                .or_else(|| read_plain_attr(node, "codebase"));
            if let Some(raw) = ref_attr {
                ctx.record_resolved(
                    &raw,
                    StaticResourceKind::Other,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            node.remove_from_parent();
            true
        }
        _ if is_smil_element(local) => {
            let mut candidates = Vec::new();
            if let Some(val) = read_plain_attr(node, "to") {
                candidates.push(val);
            }
            if let Some(val) = read_plain_attr(node, "from") {
                candidates.push(val);
            }
            for (_, val) in collect_href_attrs(node) {
                candidates.push(val);
            }
            for raw in candidates {
                if normalized_scheme(raw.trim()).is_some() {
                    ctx.record_resolved(
                        &raw,
                        StaticResourceKind::Other,
                        StaticMissingReason::ActiveCodeRemoved,
                    );
                }
            }
            node.remove_from_parent();
            true
        }
        _ => false,
    }
}

fn sanitize_style_element(
    node: NodeRef<'_>,
    name: &QualName,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) {
    if name.ns == ns!(mathml) {
        handle_anchor(node, tree, ctx);
    } else if name.ns == ns!(svg) {
        rewrite_svg_href_attrs(node, tree, ctx);
    }

    let mut raw_css = String::new();
    let mut child = node.first_child();
    while let Some(c) = child {
        let next = c.next_sibling();
        c.query(|tn| {
            if let NodeData::Text { contents } = &tn.data {
                raw_css.push_str(contents);
            }
        });
        child = next;
    }

    node.remove_children();
    if raw_css.is_empty() {
        return;
    }

    let rewritten = ctx.rewrite_css(&raw_css);
    let final_css = if name.ns == ns!(html) {
        neutralize_html_style_lt(&rewritten)
    } else {
        std::borrow::Cow::Borrowed(rewritten.as_str())
    };
    if !final_css.is_empty() {
        let text_node = tree.new_text(final_css.as_ref());
        node.append_child(&text_node);
    }
}

fn strip_universal_attrs(node: NodeRef<'_>, ctx: &mut RewriteContext<'_>) {
    let mut ping_urls: Vec<String> = Vec::new();
    let mut css_attrs: Vec<(QualName, String)> = Vec::new();

    node.update(|tn| {
        let NodeData::Element(el) = &mut tn.data else {
            return;
        };
        el.attrs.retain(|attr| {
            let lower = attr.name.local.to_ascii_lowercase();
            let local = xml_local_name(&lower);
            if is_universal_dropped_attr(local) {
                return false;
            }
            if local == "ping" {
                for token in attr.value.split_ascii_whitespace() {
                    ping_urls.push(token.to_owned());
                }
                return false;
            }
            if local == "attributionsrc" {
                let trimmed = attr.value.trim();
                if !trimmed.is_empty() {
                    ping_urls.push(trimmed.to_owned());
                }
                return false;
            }
            if local == "style"
                || (SVG_PRESENTATION_URL_ATTRS.contains(&local)
                    && (attr.value.contains('(') || attr.value.contains('\\')))
            {
                css_attrs.push((attr.name.clone(), attr.value.to_string()));
            }
            true
        });
    });

    for raw in ping_urls {
        ctx.record_resolved(
            &raw,
            StaticResourceKind::Other,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }

    for (qname, css) in css_attrs {
        let rewritten = ctx.rewrite_css(&css);
        update_attr_by_qname(node, &qname, &rewritten);
    }
}

/// Returns `true` if the element survives and its children should be walked.
fn rewrite_tag_specific(
    node: NodeRef<'_>,
    name: &QualName,
    local: &str,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) -> Result<bool, BuildFailure> {
    let mut survived = true;
    match local {
        "meta" => survived = handle_meta(node, ctx),
        "link" => survived = handle_link(node, tree, ctx),
        "a" | "area" => handle_anchor(node, tree, ctx),
        "img" => handle_img_or_source(node, StaticResourceKind::Image, true, tree, ctx),
        "source" => handle_img_or_source(node, StaticResourceKind::Media, false, tree, ctx),
        "iframe" | "frame" => handle_frame(node, tree, ctx)?,
        "form" => strip_external_attr(node, "action", ctx),
        "button" => strip_external_attr(node, "formaction", ctx),
        "input" => {
            strip_external_attr(node, "formaction", ctx);
            if let Some(src) = find_plain_attr_name(node, "src") {
                rewrite_or_strip_attr(
                    node,
                    &src,
                    StaticResourceKind::Image,
                    false,
                    true,
                    tree,
                    ctx,
                );
            }
        }
        "video" => {
            if let Some(src) = find_plain_attr_name(node, "src") {
                rewrite_or_strip_attr(node, &src, StaticResourceKind::Media, true, true, tree, ctx);
            }
            if let Some(poster) = find_plain_attr_name(node, "poster") {
                rewrite_or_strip_attr(
                    node,
                    &poster,
                    StaticResourceKind::Image,
                    false,
                    true,
                    tree,
                    ctx,
                );
            }
        }
        "audio" | "track" => {
            if let Some(src) = find_plain_attr_name(node, "src") {
                rewrite_or_strip_attr(
                    node,
                    &src,
                    StaticResourceKind::Media,
                    false,
                    true,
                    tree,
                    ctx,
                );
            }
        }
        _ if is_svg_href_tag(local) => rewrite_svg_href_attrs(node, tree, ctx),
        _ => {}
    }

    if survived && !matches!(local, "a" | "area" | "link") && !is_svg_href_tag(local) {
        if name.ns == ns!(mathml) {
            handle_anchor(node, tree, ctx);
        } else if name.ns == ns!(svg) {
            rewrite_svg_href_attrs(node, tree, ctx);
        }
    }

    Ok(survived)
}

fn is_svg_href_tag(local: &str) -> bool {
    matches!(
        local,
        "use"
            | "image"
            | "feimage"
            | "pattern"
            | "lineargradient"
            | "radialgradient"
            | "filter"
            | "cursor"
            | "font-face-uri"
            | "color-profile"
            | "tref"
            | "altglyph"
    )
}

fn handle_meta(node: NodeRef<'_>, ctx: &mut RewriteContext<'_>) -> bool {
    let is_refresh = read_plain_attr(node, "http-equiv")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"));
    if !is_refresh {
        return true;
    }
    if let Some(content) = read_plain_attr(node, "content")
        && let Some(target) = extract_meta_refresh_url(&content)
    {
        ctx.record_resolved(
            &target,
            StaticResourceKind::Document,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    node.remove_from_parent();
    false
}

fn handle_link(node: NodeRef<'_>, tree: &Tree, ctx: &mut RewriteContext<'_>) -> bool {
    if let Some(imagesrcset_qname) = find_plain_attr_name(node, "imagesrcset") {
        if let Some(val) = read_attr_by_qname(node, &imagesrcset_qname) {
            ctx.record_stripped_srcset(&val, StaticResourceKind::Image);
        }
        remove_attr_by_qname(node, &imagesrcset_qname);
    }
    if let Some(imagesizes_qname) = find_plain_attr_name(node, "imagesizes") {
        remove_attr_by_qname(node, &imagesizes_qname);
    }

    let rel_raw = read_plain_attr(node, "rel").unwrap_or_default();
    let rels: Vec<String> = rel_raw
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    let href_qname = find_plain_attr_name(node, "href");
    let href = href_qname
        .as_ref()
        .and_then(|q| read_attr_by_qname(node, q));

    if rels.iter().any(|r| r == "stylesheet") {
        if !rewrite_html_link_href(
            node,
            href_qname.as_ref(),
            href.as_deref(),
            "stylesheet",
            StaticResourceKind::Stylesheet,
            false,
            ctx,
        ) {
            return false;
        }
        sanitize_prefixed_link_hrefs(node, false, tree, ctx);
        return true;
    }

    let icon_rels: Vec<&str> = rels
        .iter()
        .map(String::as_str)
        .filter(|r| matches!(*r, "icon" | "shortcut" | "apple-touch-icon"))
        .collect();
    if !icon_rels.is_empty() {
        let normalized_rel = icon_rels.join(" ");
        if !rewrite_html_link_href(
            node,
            href_qname.as_ref(),
            href.as_deref(),
            &normalized_rel,
            StaticResourceKind::Image,
            true,
            ctx,
        ) {
            return false;
        }
        sanitize_prefixed_link_hrefs(node, true, tree, ctx);
        return true;
    }

    for (_, raw_href) in collect_href_attrs(node) {
        ctx.record_resolved(
            &raw_href,
            StaticResourceKind::Other,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    node.remove_from_parent();
    false
}

fn rewrite_html_link_href(
    node: NodeRef<'_>,
    href_qname: Option<&QualName>,
    raw_href: Option<&str>,
    normalized_rel: &str,
    kind: StaticResourceKind,
    allow_data: bool,
    ctx: &mut RewriteContext<'_>,
) -> bool {
    let (Some(qname), Some(raw)) = (href_qname, raw_href) else {
        node.remove_from_parent();
        return false;
    };
    match ctx.rewrite_ref(raw, kind, false, allow_data) {
        RefOutcome::Keep => {
            node.set_attr("rel", normalized_rel);
            if let Some(as_qname) = find_plain_attr_name(node, "as") {
                remove_attr_by_qname(node, &as_qname);
            }
            true
        }
        RefOutcome::Rewritten(rel_path) => {
            node.set_attr("rel", normalized_rel);
            if let Some(as_qname) = find_plain_attr_name(node, "as") {
                remove_attr_by_qname(node, &as_qname);
            }
            update_attr_by_qname(node, qname, &rel_path);
            true
        }
        RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {
            node.remove_from_parent();
            false
        }
    }
}

fn sanitize_prefixed_link_hrefs(
    node: NodeRef<'_>,
    allow_data: bool,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) {
    for (qname, _) in collect_href_attrs(node) {
        if qname.ns != ns!() || qname.local != local_name!("href") {
            rewrite_or_strip_attr(
                node,
                &qname,
                StaticResourceKind::Image,
                false,
                allow_data,
                tree,
                ctx,
            );
        }
    }
}

fn handle_frame(
    node: NodeRef<'_>,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) -> Result<(), BuildFailure> {
    // Eliminates unescaped fallback text that `HtmlSerializer` writes raw inside `<iframe>`.
    node.remove_children();

    if let Some(srcdoc_qname) = find_plain_attr_name(node, "srcdoc")
        && let Some(srcdoc) = read_attr_by_qname(node, &srcdoc_qname)
    {
        match ctx.sanitize_srcdoc(&srcdoc)? {
            Some(clean) => update_attr_by_qname(node, &srcdoc_qname, &clean),
            None => remove_attr_by_qname(node, &srcdoc_qname),
        }
    }

    if let Some(src_qname) = find_plain_attr_name(node, "src") {
        rewrite_or_strip_attr(
            node,
            &src_qname,
            StaticResourceKind::Frame,
            true,
            false,
            tree,
            ctx,
        );
    }
    Ok(())
}

fn handle_anchor(node: NodeRef<'_>, tree: &Tree, ctx: &mut RewriteContext<'_>) {
    let mut badged = false;
    for (qname, raw_href) in collect_href_attrs(node) {
        match ctx.rewrite_ref(&raw_href, StaticResourceKind::Document, true, true) {
            RefOutcome::Keep => {}
            RefOutcome::Rewritten(rel) => update_attr_by_qname(node, &qname, &rel),
            RefOutcome::Missing(url) => {
                remove_attr_by_qname(node, &qname);
                node.set_attr("data-goodfetch-missing", &url);
                node.set_attr("aria-disabled", "true");
                if !badged {
                    insert_missing_badge(node, tree, &url);
                    badged = true;
                }
            }
            RefOutcome::ActiveRemoved => {
                remove_attr_by_qname(node, &qname);
                node.set_attr("data-goodfetch-stripped", "active");
            }
        }
    }
}

fn handle_img_or_source(
    node: NodeRef<'_>,
    kind: StaticResourceKind,
    show_badge: bool,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) {
    if let Some(src_qname) = find_plain_attr_name(node, "src") {
        rewrite_or_strip_attr(node, &src_qname, kind, show_badge, true, tree, ctx);
    }
    if let Some(srcset_qname) = find_plain_attr_name(node, "srcset")
        && let Some(srcset) = read_attr_by_qname(node, &srcset_qname)
    {
        let rewritten = ctx.rewrite_srcset(&srcset, kind);
        if rewritten.is_empty() {
            remove_attr_by_qname(node, &srcset_qname);
        } else {
            update_attr_by_qname(node, &srcset_qname, &rewritten);
        }
    }
}

fn rewrite_svg_href_attrs(node: NodeRef<'_>, tree: &Tree, ctx: &mut RewriteContext<'_>) {
    for (qname, _) in collect_href_attrs(node) {
        rewrite_or_strip_attr(
            node,
            &qname,
            StaticResourceKind::Image,
            false,
            true,
            tree,
            ctx,
        );
    }
}

fn rewrite_or_strip_attr(
    node: NodeRef<'_>,
    qname: &QualName,
    kind: StaticResourceKind,
    show_badge: bool,
    allow_data: bool,
    tree: &Tree,
    ctx: &mut RewriteContext<'_>,
) {
    let Some(raw) = read_attr_by_qname(node, qname) else {
        return;
    };
    match ctx.rewrite_ref(&raw, kind, false, allow_data) {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => update_attr_by_qname(node, qname, &rel),
        RefOutcome::Missing(url) => {
            remove_attr_by_qname(node, qname);
            node.set_attr("data-goodfetch-missing", &url);
            if show_badge {
                insert_missing_badge(node, tree, &url);
            }
        }
        RefOutcome::ActiveRemoved => {
            remove_attr_by_qname(node, qname);
            node.set_attr("data-goodfetch-stripped", "active");
        }
    }
}

fn strip_external_attr(node: NodeRef<'_>, attr_name: &str, ctx: &mut RewriteContext<'_>) {
    let Some(qname) = find_plain_attr_name(node, attr_name) else {
        return;
    };
    let Some(raw) = read_attr_by_qname(node, &qname) else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return;
    }
    let resolved =
        resolve_url(&ctx.effective_base, trimmed).map_or_else(|| trimmed.to_owned(), |(u, _)| u);
    let reason =
        if normalized_scheme(trimmed).is_some_and(|scheme| is_dangerous_scheme(&scheme, trimmed)) {
            StaticMissingReason::ActiveCodeRemoved
        } else {
            StaticMissingReason::ExternalReferenceStripped
        };
    ctx.record_missing(resolved.clone(), StaticResourceKind::Other, reason);
    remove_attr_by_qname(node, &qname);
    node.set_attr("data-goodfetch-missing", &resolved);
}

fn insert_missing_badge(node: NodeRef<'_>, tree: &Tree, url: &str) {
    if !parent_allows_html_badge(node) {
        return;
    }
    let badge = tree.new_element("span");
    badge.set_attr("class", "goodfetch-missing-badge");
    badge.set_attr("data-goodfetch-missing", url);
    let label = tree.new_text(format!("[missing: {url}]"));
    badge.append_child(&label);
    node.insert_after(&badge);
}

/// Never inject an HTML `<span>` badge under a non-HTML parent (`<svg>`/`<math>`),
/// where WHATWG §13.2.6.5 treats `<span>` as a foreign-content breakout tag on reparse.
fn parent_allows_html_badge(node: NodeRef<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    parent
        .query(|tn| match &tn.data {
            NodeData::Element(el) => el.name.ns == ns!(html),
            NodeData::Document | NodeData::Fragment => true,
            _ => false,
        })
        .unwrap_or(false)
}

fn find_plain_attr_name(node: NodeRef<'_>, local: &str) -> Option<QualName> {
    node.query(|tn| {
        let NodeData::Element(el) = &tn.data else {
            return None;
        };
        el.attrs
            .iter()
            .find(|a| a.name.ns == ns!() && a.name.local.as_ref().eq_ignore_ascii_case(local))
            .map(|a| a.name.clone())
    })
    .flatten()
}

fn read_plain_attr(node: NodeRef<'_>, local: &str) -> Option<String> {
    node.query(|tn| {
        let NodeData::Element(el) = &tn.data else {
            return None;
        };
        el.attrs
            .iter()
            .find(|a| a.name.ns == ns!() && a.name.local.as_ref().eq_ignore_ascii_case(local))
            .map(|a| a.value.to_string())
    })
    .flatten()
}

fn collect_href_attrs(node: NodeRef<'_>) -> Vec<(QualName, String)> {
    node.query(|tn| {
        let NodeData::Element(el) = &tn.data else {
            return Vec::new();
        };
        el.attrs
            .iter()
            .filter_map(|a| {
                let lower = a.name.local.to_ascii_lowercase();
                (xml_local_name(&lower) == "href").then(|| (a.name.clone(), a.value.to_string()))
            })
            .collect()
    })
    .unwrap_or_default()
}

fn read_attr_by_qname(node: NodeRef<'_>, target: &QualName) -> Option<String> {
    node.query(|tn| {
        let NodeData::Element(el) = &tn.data else {
            return None;
        };
        el.attrs
            .iter()
            .find(|a| &a.name == target)
            .map(|a| a.value.to_string())
    })
    .flatten()
}

fn update_attr_by_qname(node: NodeRef<'_>, target: &QualName, new_value: &str) {
    node.update(|tn| {
        let NodeData::Element(el) = &mut tn.data else {
            return;
        };
        if let Some(attr) = el.attrs.iter_mut().find(|a| &a.name == target) {
            attr.value.clear();
            attr.value.push_slice(new_value);
        }
    });
}

fn remove_attr_by_qname(node: NodeRef<'_>, target: &QualName) {
    node.update(|tn| {
        let NodeData::Element(el) = &mut tn.data else {
            return;
        };
        el.attrs.retain(|a| &a.name != target);
    });
}
