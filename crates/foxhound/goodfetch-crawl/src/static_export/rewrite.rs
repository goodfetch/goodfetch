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
use lol_html::html_content::{Comment, ContentType, TextChunk, TextType};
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
    append_missing_badge, decoded_attr, extract_meta_refresh_url, extract_pi_href,
    is_dangerous_scheme, normalized_scheme, set_escaped_attr, split_next_srcset_candidate,
};

/// Maximum nesting depth when recursively sanitizing `<iframe srcdoc>`.
const MAX_SRCDOC_DEPTH: usize = 8;

/// Whether the document being sanitized is parsed as HTML or standalone XML/SVG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocumentKind {
    Html,
    Svg,
}

/// SVG presentation attributes whose value may carry CSS `url(...)` references.
const SVG_PRESENTATION_URL_ATTRS: &[&str] = &[
    "fill",
    "stroke",
    "filter",
    "mask",
    "clip-path",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "cursor",
];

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
    style: Selector,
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
            style: compile("style"),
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
        let effective_base = self.extract_effective_base(input, doc_url, local_path)?;
        let state = Arc::new(Mutex::new(RewriteState {
            effective_base,
            local_path: local_path.to_owned(),
            ns: Arc::clone(ns),
            doc_kind,
            svg_depth: usize::from(doc_kind == DocumentKind::Svg),
            missing: Vec::new(),
            style_buf: String::new(),
            style_text_type: None,
            depth,
            base: self.base.clone(),
            every: self.every.clone(),
            style: self.style.clone(),
        }));
        let output = Arc::new(Mutex::new(Vec::with_capacity(input.len())));

        let mut settings = Settings::new_send()
            .with_strict(false)
            .with_adjust_charset_on_meta_tag(false)
            .with_encoding(AsciiCompatibleEncoding::utf_8());

        let cm_state = Arc::clone(&state);
        settings = settings.append_document_content_handler(
            DocumentContentHandlers::default().comments(move |comment: &mut Comment<'_>| {
                handle_comment(&cm_state, comment);
                Ok(())
            }),
        );

        let el_state = Arc::clone(&state);
        settings = settings.append_element_content_handler((
            Cow::Borrowed(&self.every),
            ElementContentHandlers::default()
                .element(move |el: &mut Element<'_, '_>| handle_element(&el_state, el)),
        ));

        let st_state = Arc::clone(&state);
        settings = settings.append_element_content_handler((
            Cow::Borrowed(&self.style),
            ElementContentHandlers::default().text(move |chunk: &mut TextChunk<'_>| {
                handle_style_text(&st_state, chunk);
                Ok(())
            }),
        ));

        let out_sink = Arc::clone(&output);
        let mut rewriter = HtmlRewriter::new(settings, move |bytes: &[u8]| {
            out_sink.lock().extend_from_slice(bytes);
        });
        rewriter.write(input).map_err(|error| {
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

struct RewriteState {
    effective_base: String,
    local_path: String,
    ns: Arc<Namespace>,
    doc_kind: DocumentKind,
    svg_depth: usize,
    missing: Vec<(String, StaticResourceKind, StaticMissingReason)>,
    style_buf: String,
    style_text_type: Option<TextType>,
    depth: usize,
    base: Selector,
    every: Selector,
    style: Selector,
}

impl RewriteState {
    fn record_missing(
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
    fn rewrite_ref(
        &mut self,
        raw_ref: &str,
        kind: StaticResourceKind,
        allow_mailto_tel: bool,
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
                return RefOutcome::Keep;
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
            style: self.style.clone(),
        }
    }
}

enum RefOutcome {
    Keep,
    Rewritten(String),
    Missing(String),
    ActiveRemoved,
}

/// Strips XML processing instructions (`<?xml-stylesheet ...?>`, etc.), which
/// `lol_html` emits as bogus comments starting with `?`, while keeping the
/// harmless `<?xml ...?>` declaration.
fn handle_comment(state: &Arc<Mutex<RewriteState>>, comment: &mut Comment<'_>) {
    let text = comment.text();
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

fn handle_style_text(state: &Arc<Mutex<RewriteState>>, chunk: &mut TextChunk<'_>) {
    let mut guard = state.lock();
    guard.style_buf.push_str(chunk.as_str());
    let text_type = *guard
        .style_text_type
        .get_or_insert_with(|| chunk.text_type());
    if chunk.last_in_text_node() {
        let raw_css = std::mem::take(&mut guard.style_buf);
        guard.style_text_type = None;
        let base = guard.effective_base.clone();
        let local_path = guard.local_path.clone();
        let ns = Arc::clone(&guard.ns);
        let xml_entity_text = text_type != TextType::CDataSection
            && (text_type == TextType::Data
                || guard.doc_kind == DocumentKind::Svg
                || guard.svg_depth > 0);
        let decoded: Cow<'_, str> = if xml_entity_text {
            decode_text(&raw_css)
        } else {
            Cow::Borrowed(&raw_css)
        };
        let mut local_missing = MissingCollector::default();
        let rewritten = rewrite_css_text(&decoded, &base, &local_path, &ns, &mut local_missing);
        for item in local_missing.into_vec() {
            guard.record_missing(item.url, item.kind, item.reason);
        }
        if text_type == TextType::CDataSection {
            let safe = rewritten.replace("]]>", "] ]>");
            chunk.replace(&safe, ContentType::Html);
        } else {
            chunk.replace(&rewritten, ContentType::Text);
        }
    } else {
        chunk.remove();
    }
}

fn handle_element(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let tag = el.tag_name().to_ascii_lowercase();

    // 1. Completely remove active/base/noscript/SMIL elements.
    if handle_removed_element(state, el, &tag) {
        return Ok(());
    }

    // Track inline `<svg>` depth for SVG `<style>` XML-entity handling.
    if tag == "svg" && !el.is_self_closing() {
        state.lock().svg_depth += 1;
        let end_state = Arc::clone(state);
        el.on_end_tag(Box::new(move |_| {
            let mut guard = end_state.lock();
            guard.svg_depth = guard.svg_depth.saturating_sub(1);
            Ok(())
        }))?;
    }

    // 2. Strip inline event handlers (`on*`), `ping`, `attributionsrc`,
    //    neutralize inline `style="..."`, and sanitize SVG presentation `url()`.
    strip_universal_attrs(state, el);

    // 3. Tag-specific link/asset/frame/form/SVG rewriting.
    match tag.as_str() {
        "head" => {
            if state.lock().doc_kind == DocumentKind::Html {
                el.prepend("<link rel=\"icon\" href=\"data:,\">", ContentType::Html);
            }
        }
        "meta" => handle_meta(state, el),
        "link" => handle_link(state, el),
        "a" | "area" => handle_anchor(state, el),
        "img" => handle_img_or_source(state, el, StaticResourceKind::Image, true),
        "source" => handle_img_or_source(state, el, StaticResourceKind::Media, false),
        "iframe" | "frame" => handle_frame(state, el)?,
        "form" => strip_external_attr(state, el, "action"),
        "button" => strip_external_attr(state, el, "formaction"),
        "input" => {
            strip_external_attr(state, el, "formaction");
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Image, false);
        }
        "video" => {
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Media, true);
            rewrite_or_strip_attr(state, el, "poster", StaticResourceKind::Image, false);
        }
        "audio" | "track" => {
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Media, false);
        }
        "use" | "image" | "feimage" | "pattern" | "lineargradient" | "radialgradient"
        | "filter" | "cursor" | "font-face-uri" | "color-profile" | "tref" | "altglyph" => {
            rewrite_or_strip_attr(state, el, "href", StaticResourceKind::Image, false);
            rewrite_or_strip_attr(state, el, "xlink:href", StaticResourceKind::Image, false);
        }
        _ => {}
    }

    // Legacy `background` attribute on `<body>`/`<table>`/`<td>`.
    if el.get_attribute("background").is_some() {
        rewrite_or_strip_attr(state, el, "background", StaticResourceKind::Image, false);
    }
    Ok(())
}

fn handle_removed_element(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    tag: &str,
) -> bool {
    match tag {
        "base" | "noscript" => {
            el.remove();
            true
        }
        "script" => {
            let ref_attr = decoded_attr(el, "src")
                .or_else(|| decoded_attr(el, "href"))
                .or_else(|| decoded_attr(el, "xlink:href"));
            if let Some(src) = ref_attr {
                let mut guard = state.lock();
                let resolved = resolve_url(&guard.effective_base, &src)
                    .map_or_else(|| src.trim().to_owned(), |(u, _)| u);
                guard.record_missing(
                    resolved,
                    StaticResourceKind::ScriptStripped,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            el.remove();
            true
        }
        "object" | "embed" | "applet" => {
            let ref_attr = decoded_attr(el, "data")
                .or_else(|| decoded_attr(el, "src"))
                .or_else(|| decoded_attr(el, "codebase"));
            if let Some(raw) = ref_attr {
                let mut guard = state.lock();
                let resolved = resolve_url(&guard.effective_base, &raw)
                    .map_or_else(|| raw.trim().to_owned(), |(u, _)| u);
                guard.record_missing(
                    resolved,
                    StaticResourceKind::Other,
                    StaticMissingReason::ActiveCodeRemoved,
                );
            }
            el.remove();
            true
        }
        "set" | "animate" | "animatemotion" | "animatetransform" | "mpath" | "discard" => {
            for attr_name in ["to", "from", "href", "xlink:href"] {
                if let Some(raw) = decoded_attr(el, attr_name) {
                    let trimmed = raw.trim();
                    if normalized_scheme(trimmed).is_some() {
                        let mut guard = state.lock();
                        let resolved = resolve_url(&guard.effective_base, trimmed)
                            .map_or_else(|| trimmed.to_owned(), |(u, _)| u);
                        guard.record_missing(
                            resolved,
                            StaticResourceKind::Other,
                            StaticMissingReason::ActiveCodeRemoved,
                        );
                    }
                }
            }
            el.remove();
            true
        }
        _ => false,
    }
}

fn strip_universal_attrs(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let mut to_remove: Vec<String> = Vec::new();
    let mut ping_urls: Vec<String> = Vec::new();
    let mut css_attrs: Vec<(String, String)> = Vec::new();

    for attr in el.attributes() {
        let name = attr.name();
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on") && lower.len() > 2 {
            to_remove.push(name);
        } else if lower == "ping" {
            let raw = attr.value();
            let decoded = decode_attribute_value(&raw);
            for token in decoded.split_ascii_whitespace() {
                ping_urls.push(token.to_owned());
            }
            to_remove.push(name);
        } else if lower == "attributionsrc" {
            let raw = attr.value();
            let decoded = decode_attribute_value(&raw);
            if !decoded.trim().is_empty() {
                ping_urls.push(decoded.trim().to_owned());
            }
            to_remove.push(name);
        } else if lower == "style" {
            let raw = attr.value();
            css_attrs.push((name, decode_attribute_value(&raw).into_owned()));
        } else if SVG_PRESENTATION_URL_ATTRS.contains(&lower.as_str()) {
            let raw = attr.value();
            let decoded = decode_attribute_value(&raw);
            if decoded.contains('(') || decoded.contains('\\') {
                css_attrs.push((name, decoded.into_owned()));
            }
        }
    }

    for name in to_remove {
        el.remove_attribute(&name);
    }

    if !ping_urls.is_empty() {
        let mut guard = state.lock();
        for raw in ping_urls {
            let resolved = resolve_url(&guard.effective_base, &raw).map_or(raw, |(u, _)| u);
            guard.record_missing(
                resolved,
                StaticResourceKind::Other,
                StaticMissingReason::ExternalReferenceStripped,
            );
        }
    }

    for (attr_name, css) in css_attrs {
        let rewritten = {
            let mut guard = state.lock();
            let base = guard.effective_base.clone();
            let local_path = guard.local_path.clone();
            let ns = Arc::clone(&guard.ns);
            let mut local_missing = MissingCollector::default();
            let out = rewrite_css_text(&css, &base, &local_path, &ns, &mut local_missing);
            for item in local_missing.into_vec() {
                guard.record_missing(item.url, item.kind, item.reason);
            }
            out
        };
        set_escaped_attr(el, &attr_name, &rewritten);
    }
}

fn handle_meta(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let is_refresh =
        decoded_attr(el, "http-equiv").is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"));
    if !is_refresh {
        return;
    }
    if let Some(content) = decoded_attr(el, "content")
        && let Some(target) = extract_meta_refresh_url(&content)
    {
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, &target).map_or(target, |(u, _)| u);
        guard.record_missing(
            resolved,
            StaticResourceKind::Document,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
    el.remove();
}

fn handle_link(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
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
            el.remove();
            return;
        };
        let outcome = state
            .lock()
            .rewrite_ref(&raw_href, StaticResourceKind::Stylesheet, false);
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
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => el.remove(),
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
            el.remove();
            return;
        };
        let normalized_rel = icon_rels.join(" ");
        let outcome = state
            .lock()
            .rewrite_ref(&raw_href, StaticResourceKind::Image, false);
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
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => el.remove(),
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
    el.remove();
}

fn record_stripped_srcset(
    state: &Arc<Mutex<RewriteState>>,
    srcset: &str,
    kind: StaticResourceKind,
) {
    let mut rest = srcset.trim();
    while !rest.is_empty() {
        let (candidate, next) = split_next_srcset_candidate(rest);
        rest = next;
        let candidate = candidate.trim();
        if candidate.is_empty() {
            continue;
        }
        let url_part = match candidate.find(char::is_whitespace) {
            Some(idx) => &candidate[..idx],
            None => candidate,
        };
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, url_part)
            .map_or_else(|| url_part.to_owned(), |(u, _)| u);
        guard.record_missing(
            resolved,
            kind,
            StaticMissingReason::ExternalReferenceStripped,
        );
    }
}

fn handle_anchor(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let mut badged = false;
    rewrite_anchor_attr(state, el, "href", &mut badged);
    rewrite_anchor_attr(state, el, "xlink:href", &mut badged);
}

fn rewrite_anchor_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
    badged: &mut bool,
) {
    let Some(raw_href) = decoded_attr(el, attr_name) else {
        return;
    };
    let outcome = state
        .lock()
        .rewrite_ref(&raw_href, StaticResourceKind::Document, true);
    match outcome {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => set_escaped_attr(el, attr_name, &rel),
        RefOutcome::Missing(url) => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-missing", &url);
            set_escaped_attr(el, "aria-disabled", "true");
            if !*badged {
                append_missing_badge(el, &url);
                *badged = true;
            }
        }
        RefOutcome::ActiveRemoved => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-stripped", "active");
        }
    }
}

fn handle_img_or_source(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    kind: StaticResourceKind,
    show_badge: bool,
) {
    rewrite_or_strip_attr(state, el, "src", kind, show_badge);
    if let Some(srcset) = decoded_attr(el, "srcset") {
        let rewritten = rewrite_srcset(state, &srcset, kind);
        if rewritten.is_empty() {
            el.remove_attribute("srcset");
        } else {
            set_escaped_attr(el, "srcset", &rewritten);
        }
    }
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

    rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Frame, true);
    Ok(())
}

fn rewrite_or_strip_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
    kind: StaticResourceKind,
    show_badge: bool,
) {
    let Some(raw) = decoded_attr(el, attr_name) else {
        return;
    };
    let outcome = state.lock().rewrite_ref(&raw, kind, false);
    match outcome {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => set_escaped_attr(el, attr_name, &rel),
        RefOutcome::Missing(url) => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-missing", &url);
            if show_badge {
                append_missing_badge(el, &url);
            }
        }
        RefOutcome::ActiveRemoved => {
            el.remove_attribute(attr_name);
            set_escaped_attr(el, "data-goodfetch-stripped", "active");
        }
    }
}

fn strip_external_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
) {
    let Some(raw) = decoded_attr(el, attr_name) else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return;
    }
    let resolved = {
        let mut guard = state.lock();
        let resolved = resolve_url(&guard.effective_base, trimmed)
            .map_or_else(|| trimmed.to_owned(), |(u, _)| u);
        let reason = if normalized_scheme(trimmed)
            .is_some_and(|scheme| is_dangerous_scheme(&scheme, trimmed))
        {
            StaticMissingReason::ActiveCodeRemoved
        } else {
            StaticMissingReason::ExternalReferenceStripped
        };
        guard.record_missing(resolved.clone(), StaticResourceKind::Other, reason);
        resolved
    };
    el.remove_attribute(attr_name);
    set_escaped_attr(el, "data-goodfetch-missing", &resolved);
}

fn rewrite_srcset(
    state: &Arc<Mutex<RewriteState>>,
    srcset: &str,
    kind: StaticResourceKind,
) -> String {
    let mut kept = Vec::new();
    let mut rest = srcset.trim();
    while !rest.is_empty() {
        let (candidate, next) = split_next_srcset_candidate(rest);
        rest = next;
        let candidate = candidate.trim();
        if candidate.is_empty() {
            continue;
        }
        let (url_part, descriptor) = match candidate.find(char::is_whitespace) {
            Some(idx) => (&candidate[..idx], candidate[idx..].trim()),
            None => (candidate, ""),
        };
        let outcome = state.lock().rewrite_ref(url_part, kind, false);
        match outcome {
            RefOutcome::Keep => kept.push(candidate.to_owned()),
            RefOutcome::Rewritten(rel) => {
                if descriptor.is_empty() {
                    kept.push(rel);
                } else {
                    kept.push(format!("{rel} {descriptor}"));
                }
            }
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {}
        }
    }
    kept.join(", ")
}

#[cfg(test)]
mod tests;
