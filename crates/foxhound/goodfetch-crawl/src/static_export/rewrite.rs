//! Streaming HTML/SVG/CSS/`srcdoc` sanitizer and local-link rewriter (#4867).
//!
//! Uses `lol_html::send::HtmlRewriter` with selectors compiled once per export
//! through `CountedWork::compile_stream_selector` (ADR 0140). Decodes HTML
//! character references on inspected attributes and XML/SVG `<style>` text
//! before sanitizing, re-escapes `&`/`<`/`>` on written attributes, strips
//! active code (`<script>`, `<noscript>`, `on*` handlers, `javascript:`/
//! `vbscript:`/active `data:` URLs, `<object>`, `<embed>`, `<applet>`, SVG
//! SMIL animations, XML `<?xml-stylesheet?>` PIs) and automatic network
//! references (`<base>`, `<meta http-equiv="refresh">`, non-stylesheet/icon
//! `<link rel>` tokens & `imagesrcset`, `ping`, `attributionsrc`, `<input
//! src>`, uncaptured `srcset`, CSS `@import`/`url()`/`image-set()`/`src()`,
//! SVG presentation `url()` attributes, external SVG `href`/`xlink:href`,
//! `<form action>`, `<video poster>`, and nested `<iframe srcdoc>`). Missing
//! items remain visibly marked without triggering any network request.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_extractor::{decode_attribute_value, decode_text};
use goodfetch_protocol::foxhound::static_export::{
    StaticMissingReason, StaticMissingResource, StaticResourceKind,
};
use lol_html::html_content::{
    Comment, ContentType, Doctype, DocumentEnd, EndTag, TextChunk, TextType,
};
use lol_html::send::{
    DocumentContentHandlers, Element, ElementContentHandlers, HtmlRewriter, Settings,
};
use lol_html::{AsciiCompatibleEncoding, Selector};

use crate::sync::Mutex;

use super::BuildFailure;
use super::namespace::{Namespace, relative_link, resolve_url};

mod css;
mod markup;

pub(super) use css::rewrite_css_text;
use markup::{
    decoded_attr, extract_pi_href, handle_anchor, handle_img_or_source, handle_meta,
    handle_removed_element, href_attr_names, is_dangerous_scheme, normalize_xml_cdata,
    normalized_scheme, record_stripped_srcset, remove_element, rewrite_or_strip_attr,
    set_escaped_attr, strip_external_attr, strip_universal_attrs, xml_local_name,
};

/// Maximum nesting depth when recursively sanitizing `<iframe srcdoc>`.
const MAX_SRCDOC_DEPTH: usize = 8;

/// Whether the document being sanitized is parsed as HTML or standalone XML/SVG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocumentKind {
    Html,
    Svg,
}

/// Collects missing/stripped dependencies in deterministic sorted order.
#[derive(Default, Debug)]
pub(super) struct MissingCollector {
    entries: BTreeMap<(String, StaticResourceKind, StaticMissingReason), BTreeSet<String>>,
}

impl MissingCollector {
    pub(super) fn record(
        &mut self,
        url: String,
        referenced_by: &str,
        kind: StaticResourceKind,
        reason: StaticMissingReason,
    ) {
        if url.is_empty() {
            return;
        }
        self.entries
            .entry((url, kind, reason))
            .or_default()
            .insert(referenced_by.to_owned());
    }

    pub(super) fn into_vec(self) -> Vec<StaticMissingResource> {
        self.entries
            .into_iter()
            .map(|((url, kind, reason), refs)| StaticMissingResource {
                url,
                referenced_by: refs.into_iter().collect(),
                kind,
                reason,
            })
            .collect()
    }
}

/// Reusable streaming HTML/SVG/CSS sanitizer whose `lol_html` selectors are
/// compiled once per export on `CountedWork`.
#[derive(Debug)]
pub(super) struct HtmlSanitizer {
    base: Selector,
    every: Selector,
}

impl HtmlSanitizer {
    /// Compiles the fixed sanitizer selectors once on `work`.
    pub(super) fn new(work: &CountedWork) -> Self {
        let compile = |sel: &'static str| {
            work.compile_stream_selector(Row::PageSelectorCompilations, sel)
                .expect("invariant: static sanitizer selector is valid CSS")
        };
        Self {
            base: compile("base[href]"),
            every: compile("*"),
        }
    }

    /// Sanitizes and rewrites one HTML or standalone SVG document captured at
    /// `doc_url` and placed at `local_path` in `ns`.
    pub(super) fn rewrite_document(
        &self,
        input: &[u8],
        doc_url: &str,
        local_path: &str,
        ns: &Arc<Namespace>,
        doc_kind: DocumentKind,
        missing: &mut MissingCollector,
    ) -> Result<Vec<u8>, BuildFailure> {
        self.rewrite_document_depth(input, doc_url, local_path, ns, doc_kind, missing, 0)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recursive srcdoc sanitizer carries document context and depth explicitly"
    )]
    fn rewrite_document_depth(
        &self,
        input: &[u8],
        doc_url: &str,
        local_path: &str,
        ns: &Arc<Namespace>,
        doc_kind: DocumentKind,
        missing: &mut MissingCollector,
        depth: usize,
    ) -> Result<Vec<u8>, BuildFailure> {
        let normalized = if doc_kind == DocumentKind::Svg {
            normalize_xml_cdata(input)
        } else {
            Cow::Borrowed(input)
        };
        let effective_base = self.extract_effective_base(&normalized, doc_url, local_path)?;
        let state = Arc::new(Mutex::new(RewriteState {
            effective_base,
            local_path: local_path.to_owned(),
            ns: Arc::clone(ns),
            doc_kind,
            svg_depth: usize::from(doc_kind == DocumentKind::Svg),
            math_depth: 0,
            missing: Vec::new(),
            style_stack: Vec::new(),
            depth,
            base: self.base.clone(),
            every: self.every.clone(),
        }));
        let output = Arc::new(Mutex::new(Vec::with_capacity(normalized.len())));

        let mut settings = Settings::new_send()
            .with_strict(false)
            .with_adjust_charset_on_meta_tag(false)
            .with_encoding(AsciiCompatibleEncoding::utf_8());

        let dt_state = Arc::clone(&state);
        let cm_state = Arc::clone(&state);
        let tx_state = Arc::clone(&state);
        let end_state = Arc::clone(&state);
        settings = settings.append_document_content_handler(
            DocumentContentHandlers::default()
                .doctype(move |doctype: &mut Doctype<'_>| {
                    handle_doctype(&dt_state, doctype);
                    Ok(())
                })
                .comments(move |comment: &mut Comment<'_>| {
                    handle_comment(&cm_state, comment);
                    Ok(())
                })
                .text(move |chunk: &mut TextChunk<'_>| {
                    handle_document_text(&tx_state, chunk);
                    Ok(())
                })
                .end(move |end: &mut DocumentEnd<'_>| {
                    handle_document_end(&end_state, end);
                    Ok(())
                }),
        );

        let el_state = Arc::clone(&state);
        settings = settings.append_element_content_handler((
            Cow::Borrowed(&self.every),
            ElementContentHandlers::default()
                .element(move |el: &mut Element<'_, '_>| handle_element(&el_state, el)),
        ));

        let out_sink = Arc::clone(&output);
        let mut rewriter = HtmlRewriter::new(settings, move |bytes: &[u8]| {
            out_sink.lock().extend_from_slice(bytes);
        });
        rewriter.write(&normalized).map_err(|error| {
            BuildFailure::Unreadable(format!("could not sanitize `{local_path}`: {error}"))
        })?;
        rewriter.end().map_err(|error| {
            BuildFailure::Unreadable(format!(
                "could not finish sanitizing `{local_path}`: {error}"
            ))
        })?;

        let recorded = std::mem::take(&mut state.lock().missing);
        for (url, kind, reason) in recorded {
            missing.record(url, local_path, kind, reason);
        }
        Ok(std::mem::take(&mut *output.lock()))
    }

    /// Reads the first `<base href="...">` in `html` and resolves it against
    /// `doc_url`, returning the effective base URL for the whole document.
    fn extract_effective_base(
        &self,
        html: &[u8],
        doc_url: &str,
        local_path: &str,
    ) -> Result<String, BuildFailure> {
        let found: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let mut settings = Settings::new_send()
            .with_strict(false)
            .with_adjust_charset_on_meta_tag(false)
            .with_encoding(AsciiCompatibleEncoding::utf_8());
        let found_in = Arc::clone(&found);
        settings = settings.append_element_content_handler((
            Cow::Borrowed(&self.base),
            ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
                let mut slot = found_in.lock();
                if slot.is_none()
                    && let Some(href) = decoded_attr(el, "href")
                    && !href.trim().is_empty()
                {
                    *slot = Some(href);
                }
                Ok(())
            }),
        ));
        let mut rewriter = HtmlRewriter::new(settings, |_: &[u8]| {});
        rewriter.write(html).map_err(|error| {
            BuildFailure::Unreadable(format!(
                "could not scan `<base>` in `{local_path}`: {error}"
            ))
        })?;
        rewriter.end().map_err(|error| {
            BuildFailure::Unreadable(format!(
                "could not finish `<base>` scan in `{local_path}`: {error}"
            ))
        })?;

        let base_href = found.lock().take();
        Ok(
            match base_href.and_then(|href| resolve_url(doc_url, &href)) {
                Some((resolved, _)) => resolved,
                None => doc_url.to_owned(),
            },
        )
    }
}

/// Buffered state for one open `<style>` or `<*:style>` element so comments
/// and CDATA boundaries cannot split CSS tokens across chunks.
struct StyleFrame {
    node_buf: String,
    node_text_type: Option<TextType>,
    full_css: String,
    xml_entities: bool,
    is_html_style: bool,
    saw_non_rawtext: bool,
}

pub(super) struct RewriteState {
    pub(super) effective_base: String,
    pub(super) local_path: String,
    pub(super) ns: Arc<Namespace>,
    doc_kind: DocumentKind,
    svg_depth: usize,
    math_depth: usize,
    missing: Vec<(String, StaticResourceKind, StaticMissingReason)>,
    style_stack: Vec<StyleFrame>,
    depth: usize,
    base: Selector,
    every: Selector,
}

impl RewriteState {
    pub(super) fn record_missing(
        &mut self,
        url: String,
        kind: StaticResourceKind,
        reason: StaticMissingReason,
    ) {
        if !url.is_empty() {
            self.missing.push((url, kind, reason));
        }
    }

    fn missing_reason_for(&self, resolved_url: &str) -> StaticMissingReason {
        if self.ns.is_excluded(resolved_url) {
            StaticMissingReason::Unauthorized
        } else {
            StaticMissingReason::NotCaptured
        }
    }

    /// Resolves `raw_ref` against `self.effective_base`, returning either a
    /// safe rewritten attribute value or `Missing`/`ActiveRemoved` after
    /// recording it in `self.missing`.
    pub(super) fn rewrite_ref(
        &mut self,
        raw_ref: &str,
        kind: StaticResourceKind,
        allow_mailto_tel: bool,
        allow_data: bool,
    ) -> RefOutcome {
        let trimmed = raw_ref.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return RefOutcome::Keep;
        }
        if let Some(scheme) = normalized_scheme(trimmed) {
            if is_dangerous_scheme(&scheme, trimmed) {
                self.record_missing(
                    trimmed.to_owned(),
                    kind,
                    StaticMissingReason::ActiveCodeRemoved,
                );
                return RefOutcome::ActiveRemoved;
            }
            if scheme == "data" {
                if allow_data {
                    return RefOutcome::Keep;
                }
                self.record_missing(
                    trimmed.to_owned(),
                    kind,
                    StaticMissingReason::ActiveCodeRemoved,
                );
                return RefOutcome::ActiveRemoved;
            }
            if allow_mailto_tel && matches!(scheme.as_str(), "mailto" | "tel") {
                return RefOutcome::Keep;
            }
            if scheme == "about" && trimmed.eq_ignore_ascii_case("about:blank") {
                return RefOutcome::Keep;
            }
            if !matches!(scheme.as_str(), "http" | "https") {
                self.record_missing(
                    trimmed.to_owned(),
                    kind,
                    StaticMissingReason::ExternalReferenceStripped,
                );
                return RefOutcome::Missing(trimmed.to_owned());
            }
        }

        let Some((resolved, fragment)) = resolve_url(&self.effective_base, trimmed) else {
            self.record_missing(
                trimmed.to_owned(),
                kind,
                StaticMissingReason::ExternalReferenceStripped,
            );
            return RefOutcome::Missing(trimmed.to_owned());
        };
        if let Some(target_path) = self.ns.local_path_for(&resolved) {
            let rel = relative_link(&self.local_path, target_path, fragment.as_deref());
            RefOutcome::Rewritten(rel)
        } else {
            let final_url = self.ns.resolve_final(&resolved);
            let reason = self.missing_reason_for(&resolved);
            self.record_missing(final_url.clone(), kind, reason);
            RefOutcome::Missing(final_url)
        }
    }

    fn nested_sanitizer(&self) -> HtmlSanitizer {
        HtmlSanitizer {
            base: self.base.clone(),
            every: self.every.clone(),
        }
    }
}

pub(super) enum RefOutcome {
    Keep,
    Rewritten(String),
    Missing(String),
    ActiveRemoved,
}

/// Strips `<!DOCTYPE ...>` in standalone SVG/XML documents to prevent external
/// DTD or entity resolution.
fn handle_doctype(state: &Arc<Mutex<RewriteState>>, doctype: &mut Doctype<'_>) {
    let mut guard = state.lock();
    if guard.doc_kind != DocumentKind::Svg {
        return;
    }
    if let Some(sys_id) = doctype.system_id()
        && !sys_id.trim().is_empty()
    {
        let resolved = resolve_url(&guard.effective_base, &sys_id)
            .map_or_else(|| sys_id.trim().to_owned(), |(u, _)| u);
        guard.record_missing(
            resolved,
            StaticResourceKind::Other,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    doctype.remove();
}

/// Handles comments, bogus-comment CDATA inside `<style>`/`<*:style>`, bogus
/// XML DTD declarations (`!entity`, `!doctype`, `!element`, `!attlist`,
/// `!notation`), and XML processing instructions (keeping only `<?xml ...?>`).
fn handle_comment(state: &Arc<Mutex<RewriteState>>, comment: &mut Comment<'_>) {
    let text = comment.text();
    {
        let mut guard = state.lock();
        if let Some(frame) = guard.style_stack.last_mut() {
            frame.saw_non_rawtext = true;
            flush_style_node_buf(frame);
            if let Some(after_cdata) = text.strip_prefix("[CDATA[") {
                let inner = after_cdata.strip_suffix("]]").unwrap_or(after_cdata);
                frame.full_css.push_str(inner);
            }
            comment.remove();
            return;
        }
    }

    let bang_body = text.strip_prefix('!').unwrap_or(&text);
    let kw = bang_body
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '[' | '>' | '"' | '\''))
        .next()
        .unwrap_or("");
    if kw.eq_ignore_ascii_case("entity")
        || kw.eq_ignore_ascii_case("doctype")
        || kw.eq_ignore_ascii_case("element")
        || kw.eq_ignore_ascii_case("attlist")
        || kw.eq_ignore_ascii_case("notation")
    {
        comment.remove();
        return;
    }

    let Some(pi_body) = text.strip_prefix('?') else {
        return;
    };
    let is_xml_decl = pi_body
        .strip_prefix("xml")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '?'));
    if is_xml_decl {
        return;
    }

    let is_stylesheet = pi_body
        .get(..14)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("xml-stylesheet"));
    if let Some(raw_href) = extract_pi_href(pi_body) {
        let decoded = decode_attribute_value(&raw_href);
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, &decoded)
            .map_or_else(|| decoded.trim().to_owned(), |(u, _)| u);
        let kind = if is_stylesheet {
            StaticResourceKind::Stylesheet
        } else {
            StaticResourceKind::Other
        };
        guard.record_missing(
            resolved,
            kind,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    comment.remove();
}

fn flush_style_node_buf(frame: &mut StyleFrame) {
    if frame.node_buf.is_empty() {
        frame.node_text_type = None;
        return;
    }
    let raw = std::mem::take(&mut frame.node_buf);
    let text_type = frame.node_text_type.take();
    let should_decode = text_type != Some(TextType::CDataSection)
        && (text_type == Some(TextType::Data) || frame.xml_entities);
    if should_decode {
        frame.saw_non_rawtext = true;
        frame.full_css.push_str(&decode_text(&raw));
    } else {
        frame.full_css.push_str(&raw);
    }
}

fn handle_document_text(state: &Arc<Mutex<RewriteState>>, chunk: &mut TextChunk<'_>) {
    let mut guard = state.lock();
    let Some(frame) = guard.style_stack.last_mut() else {
        return;
    };
    let text_type = chunk.text_type();
    if text_type != TextType::RawText {
        frame.saw_non_rawtext = true;
    }
    frame.node_buf.push_str(chunk.as_str());
    let _ = frame.node_text_type.get_or_insert(text_type);
    if chunk.last_in_text_node() {
        flush_style_node_buf(frame);
    }
    chunk.remove();
}

fn rewrite_buffered_style(
    state: &Arc<Mutex<RewriteState>>,
    mut frame: StyleFrame,
) -> (String, bool) {
    flush_style_node_buf(&mut frame);
    let emit_as_html = frame.is_html_style && !frame.saw_non_rawtext;
    let (base, local_path, ns) = {
        let guard = state.lock();
        (
            guard.effective_base.clone(),
            guard.local_path.clone(),
            Arc::clone(&guard.ns),
        )
    };
    let mut local_missing = MissingCollector::default();
    let rewritten = rewrite_css_text(&frame.full_css, &base, &local_path, &ns, &mut local_missing);
    let mut guard = state.lock();
    for item in local_missing.into_vec() {
        guard.record_missing(item.url, item.kind, item.reason);
    }
    (rewritten, emit_as_html)
}

fn neutralize_html_style_close(css: &str) -> Cow<'_, str> {
    let lower = css.to_ascii_lowercase();
    if !lower.contains("</style") {
        return Cow::Borrowed(css);
    }
    let mut out = String::with_capacity(css.len() + 8);
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find("</style") {
        let pos = cursor + rel;
        out.push_str(&css[cursor..pos]);
        out.push_str("<\\/style");
        cursor = pos + 7;
    }
    out.push_str(&css[cursor..]);
    Cow::Owned(out)
}

fn emit_style_before_end_tag(end_tag: &mut EndTag<'_>, rewritten: &str, emit_as_html: bool) {
    if emit_as_html {
        let safe = neutralize_html_style_close(rewritten);
        end_tag.before(&safe, ContentType::Html);
    } else {
        end_tag.before(rewritten, ContentType::Text);
    }
}

fn handle_document_end(state: &Arc<Mutex<RewriteState>>, end: &mut DocumentEnd<'_>) {
    let remaining: Vec<StyleFrame> = {
        let mut guard = state.lock();
        std::mem::take(&mut guard.style_stack)
    };
    for frame in remaining.into_iter().rev() {
        let (rewritten, emit_as_html) = rewrite_buffered_style(state, frame);
        if emit_as_html {
            let safe = neutralize_html_style_close(&rewritten);
            end.append(&safe, ContentType::Html);
        } else {
            end.append(&rewritten, ContentType::Text);
        }
    }
}

fn track_foreign_depth(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    local: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match local {
        "svg" => {
            state.lock().svg_depth += 1;
            let end_state = Arc::clone(state);
            el.on_end_tag(Box::new(move |_| {
                let mut guard = end_state.lock();
                guard.svg_depth = guard.svg_depth.saturating_sub(1);
                Ok(())
            }))?;
        }
        "math" => {
            state.lock().math_depth += 1;
            let end_state = Arc::clone(state);
            el.on_end_tag(Box::new(move |_| {
                let mut guard = end_state.lock();
                guard.math_depth = guard.math_depth.saturating_sub(1);
                Ok(())
            }))?;
        }
        _ => {}
    }
    Ok(())
}

fn handle_element(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let raw_tag = el.tag_name().to_ascii_lowercase();
    let local = xml_local_name(&raw_tag);
    let is_xml_self_closing = state.lock().doc_kind == DocumentKind::Svg && el.is_self_closing();
    let is_empty_element = !el.can_have_content() || is_xml_self_closing;

    // 1. Completely remove active/base/noscript/SMIL elements (matched by local name).
    if handle_removed_element(state, el, local, is_xml_self_closing) {
        return Ok(());
    }

    // Track inline `<svg>` / `<math>` depth and buffer `<style>` contents.
    if !is_empty_element {
        track_foreign_depth(state, el, local)?;
        if local == "style" {
            enter_style_element(state, el, &raw_tag)?;
        }
    }

    // 2. Strip inline event handlers (`on*`), `ping`, `attributionsrc`,
    //    neutralize inline `style="..."`, and sanitize SVG presentation `url()`.
    strip_universal_attrs(state, el);

    // 3. Tag-specific link/asset/frame/form/SVG/MathML rewriting (matched by XML local name).
    rewrite_tag_specific_attrs(state, el, &raw_tag, local, is_xml_self_closing)?;

    // Legacy `background` attribute on `<body>`/`<table>`/`<td>`.
    if el.get_attribute("background").is_some() {
        rewrite_or_strip_attr(
            state,
            el,
            "background",
            StaticResourceKind::Image,
            false,
            true,
        );
    }
    Ok(())
}

fn rewrite_tag_specific_attrs(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    raw_tag: &str,
    local: &str,
    is_xml_self_closing: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (in_svg, in_math) = {
        let guard = state.lock();
        (
            guard.doc_kind == DocumentKind::Svg
                || guard.svg_depth > 0
                || el.namespace_uri() == "http://www.w3.org/2000/svg",
            local == "math"
                || guard.math_depth > 0
                || el.namespace_uri() == "http://www.w3.org/1998/Math/MathML",
        )
    };
    match local {
        "head" => {
            if state.lock().doc_kind == DocumentKind::Html && raw_tag == "head" {
                el.prepend("<link rel=\"icon\" href=\"data:,\">", ContentType::Html);
            }
        }
        "meta" => handle_meta(state, el, is_xml_self_closing),
        "link" => handle_link(state, el, is_xml_self_closing),
        "a" | "area" => handle_anchor(state, el),
        "img" => handle_img_or_source(state, el, StaticResourceKind::Image, true),
        "source" => handle_img_or_source(state, el, StaticResourceKind::Media, false),
        "iframe" | "frame" => handle_frame(state, el)?,
        "form" => strip_external_attr(state, el, "action"),
        "button" => strip_external_attr(state, el, "formaction"),
        "input" => {
            strip_external_attr(state, el, "formaction");
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Image, false, true);
        }
        "video" => {
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Media, true, true);
            rewrite_or_strip_attr(state, el, "poster", StaticResourceKind::Image, false, true);
        }
        "audio" | "track" => {
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Media, false, true);
        }
        "use" | "image" | "feimage" | "pattern" | "lineargradient" | "radialgradient"
        | "filter" | "cursor" | "font-face-uri" | "color-profile" | "tref" | "altglyph" => {
            rewrite_svg_href_attrs(state, el);
        }
        _ if in_math => handle_anchor(state, el),
        _ if in_svg => rewrite_svg_href_attrs(state, el),
        _ => {}
    }

    if in_math
        && !el.removed()
        && matches!(
            local,
            "head"
                | "meta"
                | "img"
                | "source"
                | "iframe"
                | "frame"
                | "form"
                | "button"
                | "input"
                | "video"
                | "audio"
                | "track"
        )
    {
        handle_anchor(state, el);
    }
    Ok(())
}

fn enter_style_element(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    raw_tag: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let in_foreign_ns = el.namespace_uri() != "http://www.w3.org/1999/xhtml";
    {
        let mut guard = state.lock();
        let is_xml_or_foreign = guard.doc_kind == DocumentKind::Svg
            || in_foreign_ns
            || guard.svg_depth > 0
            || guard.math_depth > 0
            || raw_tag.contains(':');
        guard.style_stack.push(StyleFrame {
            node_buf: String::new(),
            node_text_type: None,
            full_css: String::new(),
            xml_entities: is_xml_or_foreign,
            is_html_style: !is_xml_or_foreign,
            saw_non_rawtext: false,
        });
    }
    let end_state = Arc::clone(state);
    el.on_end_tag(Box::new(move |end_tag| {
        let frame = end_state.lock().style_stack.pop();
        if let Some(frame) = frame {
            let (rewritten, emit_as_html) = rewrite_buffered_style(&end_state, frame);
            emit_style_before_end_tag(end_tag, &rewritten, emit_as_html);
        }
        Ok(())
    }))?;
    Ok(())
}

fn rewrite_svg_href_attrs(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    for attr_name in href_attr_names(el) {
        rewrite_or_strip_attr(
            state,
            el,
            &attr_name,
            StaticResourceKind::Image,
            false,
            true,
        );
    }
}

fn handle_link(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    is_xml_self_closing: bool,
) {
    // Always strip `imagesrcset`/`imagesizes` (which fire preloads even on
    // multi-token `<link rel="stylesheet preload" ...>`).
    if let Some(imagesrcset) = decoded_attr(el, "imagesrcset") {
        record_stripped_srcset(state, &imagesrcset, StaticResourceKind::Image);
        el.remove_attribute("imagesrcset");
    }
    el.remove_attribute("imagesizes");

    let rel_raw = decoded_attr(el, "rel").unwrap_or_default();
    let rels: Vec<String> = rel_raw
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    let href = decoded_attr(el, "href");

    if rels.iter().any(|r| r == "stylesheet") {
        let Some(raw_href) = href else {
            remove_element(el, is_xml_self_closing);
            return;
        };
        let outcome =
            state
                .lock()
                .rewrite_ref(&raw_href, StaticResourceKind::Stylesheet, false, false);
        match outcome {
            RefOutcome::Keep => {
                set_escaped_attr(el, "rel", "stylesheet");
                el.remove_attribute("as");
            }
            RefOutcome::Rewritten(rel) => {
                set_escaped_attr(el, "rel", "stylesheet");
                el.remove_attribute("as");
                set_escaped_attr(el, "href", &rel);
            }
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {
                remove_element(el, is_xml_self_closing);
            }
        }
        return;
    }

    let icon_rels: Vec<&str> = rels
        .iter()
        .map(String::as_str)
        .filter(|r| matches!(*r, "icon" | "shortcut" | "apple-touch-icon"))
        .collect();
    if !icon_rels.is_empty() {
        let Some(raw_href) = href else {
            remove_element(el, is_xml_self_closing);
            return;
        };
        let normalized_rel = icon_rels.join(" ");
        let outcome = state
            .lock()
            .rewrite_ref(&raw_href, StaticResourceKind::Image, false, true);
        match outcome {
            RefOutcome::Keep => {
                set_escaped_attr(el, "rel", &normalized_rel);
                el.remove_attribute("as");
            }
            RefOutcome::Rewritten(rel) => {
                set_escaped_attr(el, "rel", &normalized_rel);
                el.remove_attribute("as");
                set_escaped_attr(el, "href", &rel);
            }
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {
                remove_element(el, is_xml_self_closing);
            }
        }
        return;
    }

    // Strip preconnect, dns-prefetch, preload, prefetch, modulepreload, manifest, etc.
    if let Some(raw_href) = href
        && !raw_href.trim().is_empty()
    {
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, &raw_href)
            .map_or_else(|| raw_href.trim().to_owned(), |(u, _)| u);
        guard.record_missing(
            resolved,
            StaticResourceKind::Other,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    remove_element(el, is_xml_self_closing);
}

fn handle_frame(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(srcdoc) = decoded_attr(el, "srcdoc") {
        let sanitized = {
            let (depth, sanitizer, doc_url, local_path, ns) = {
                let guard = state.lock();
                (
                    guard.depth,
                    guard.nested_sanitizer(),
                    guard.effective_base.clone(),
                    guard.local_path.clone(),
                    Arc::clone(&guard.ns),
                )
            };
            if depth >= MAX_SRCDOC_DEPTH {
                None
            } else {
                let mut nested_missing = MissingCollector::default();
                let out = sanitizer
                    .rewrite_document_depth(
                        srcdoc.as_bytes(),
                        &doc_url,
                        &local_path,
                        &ns,
                        DocumentKind::Html,
                        &mut nested_missing,
                        depth + 1,
                    )
                    .map_err(|failure| match failure {
                        BuildFailure::Unreadable(msg) => msg,
                        BuildFailure::Cancelled => "cancelled".to_owned(),
                        BuildFailure::Empty => "empty".to_owned(),
                    })?;
                let mut guard = state.lock();
                for item in nested_missing.into_vec() {
                    guard.record_missing(item.url, item.kind, item.reason);
                }
                Some(String::from_utf8_lossy(&out).into_owned())
            }
        };
        match sanitized {
            Some(clean) => set_escaped_attr(el, "srcdoc", &clean),
            None => el.remove_attribute("srcdoc"),
        }
    }

    rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Frame, true, false);
    Ok(())
}

#[cfg(test)]
mod tests;
