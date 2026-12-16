//! Streaming HTML/SVG/CSS/`srcdoc` sanitizer and local-link rewriter (#4867).
//!
//! Uses `lol_html::send::HtmlRewriter` with selectors compiled once per export
//! through `CountedWork::compile_stream_selector` (ADR 0140). Strips all active
//! code (`<script>`, `<noscript>`, `on*` handlers, `javascript:`/`vbscript:`/
//! active `data:` URLs, `<object>`, `<embed>`, `<applet>`) and all automatic
//! network references (`<base>`, `<meta http-equiv="refresh">`, `<link
//! preconnect|dns-prefetch|preload|prefetch|modulepreload|...>`, `ping`,
//! `attributionsrc`, uncaptured `srcset`, CSS `@import`/`url()`/`image-set()`,
//! external SVG `<use>`/`<image>`, `<form action>`, `<video poster>`, and
//! nested `<iframe srcdoc>`). Missing items remain visibly marked without
//! triggering any network request.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::foxhound::static_export::{
    StaticMissingReason, StaticMissingResource, StaticResourceKind,
};
use lol_html::html_content::{ContentType, TextChunk};
use lol_html::send::{Element, ElementContentHandlers, HtmlRewriter, Settings};
use lol_html::{AsciiCompatibleEncoding, Selector};

use crate::sync::Mutex;

use super::namespace::{Namespace, relative_link, resolve_url};

mod css;

pub(super) use css::rewrite_css_text;

/// Maximum nesting depth when recursively sanitizing `<iframe srcdoc>`.
const MAX_SRCDOC_DEPTH: usize = 8;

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

    /// Sanitizes and rewrites one HTML (or SVG) document captured at `doc_url`
    /// and placed at `local_path` in `ns`.
    pub(super) fn rewrite_html(
        &self,
        html: &[u8],
        doc_url: &str,
        local_path: &str,
        ns: &Namespace,
        missing: &mut MissingCollector,
    ) -> Vec<u8> {
        self.rewrite_html_depth(html, doc_url, local_path, ns, missing, 0)
    }

    fn rewrite_html_depth(
        &self,
        html: &[u8],
        doc_url: &str,
        local_path: &str,
        ns: &Namespace,
        missing: &mut MissingCollector,
        depth: usize,
    ) -> Vec<u8> {
        let effective_base = self.extract_effective_base(html, doc_url);
        let state = Arc::new(Mutex::new(RewriteState {
            effective_base,
            local_path: local_path.to_owned(),
            ns: ns.clone(),
            missing: Vec::new(),
            style_buf: String::new(),
            depth,
            // Recurse with freshly borrowed selectors through a lightweight clone of settings.
            base: self.base.clone(),
            every: self.every.clone(),
            style: self.style.clone(),
        }));
        let output = Arc::new(Mutex::new(Vec::with_capacity(html.len())));

        let mut settings = Settings::new_send()
            .with_strict(false)
            .with_adjust_charset_on_meta_tag(false)
            .with_encoding(AsciiCompatibleEncoding::utf_8());

        let el_state = Arc::clone(&state);
        settings = settings.append_element_content_handler((
            Cow::Borrowed(&self.every),
            ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
                handle_element(&el_state, el);
                Ok(())
            }),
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
        let _ = rewriter.write(html);
        let _ = rewriter.end();

        let recorded = std::mem::take(&mut state.lock().missing);
        for (url, kind, reason) in recorded {
            missing.record(url, local_path, kind, reason);
        }
        std::mem::take(&mut *output.lock())
    }

    /// Reads the first `<base href="...">` in `html` and resolves it against
    /// `doc_url`, returning the effective base URL for the whole document.
    fn extract_effective_base(&self, html: &[u8], doc_url: &str) -> String {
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
                    && let Some(href) = el.get_attribute("href")
                    && !href.trim().is_empty()
                {
                    *slot = Some(href);
                }
                Ok(())
            }),
        ));
        let mut rewriter = HtmlRewriter::new(settings, |_: &[u8]| {});
        let _ = rewriter.write(html);
        let _ = rewriter.end();

        let base_href = found.lock().take();
        match base_href.and_then(|href| resolve_url(doc_url, &href)) {
            Some((resolved, _)) => resolved,
            None => doc_url.to_owned(),
        }
    }
}

struct RewriteState {
    effective_base: String,
    local_path: String,
    ns: Namespace,
    missing: Vec<(String, StaticResourceKind, StaticMissingReason)>,
    style_buf: String,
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
    /// safe rewritten attribute value or `None` after recording it as missing.
    fn rewrite_ref(
        &mut self,
        raw_ref: &str,
        kind: StaticResourceKind,
        allow_mailto_tel: bool,
    ) -> RefOutcome {
        let trimmed = raw_ref.trim();
        if trimmed.is_empty() {
            return RefOutcome::Keep;
        }
        if trimmed.starts_with('#') {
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

fn handle_style_text(state: &Arc<Mutex<RewriteState>>, chunk: &mut TextChunk<'_>) {
    let mut guard = state.lock();
    guard.style_buf.push_str(chunk.as_str());
    if chunk.last_in_text_node() {
        let raw_css = std::mem::take(&mut guard.style_buf);
        let base = guard.effective_base.clone();
        let local_path = guard.local_path.clone();
        let ns = guard.ns.clone();
        let mut local_missing = MissingCollector::default();
        let rewritten = rewrite_css_text(&raw_css, &base, &local_path, &ns, &mut local_missing);
        for item in local_missing.into_vec() {
            guard.record_missing(item.url, item.kind, item.reason);
        }
        chunk.replace(&rewritten, ContentType::Text);
    } else {
        chunk.remove();
    }
}

fn handle_element(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let tag = el.tag_name().to_ascii_lowercase();

    // 1. Completely remove active/base/noscript elements.
    if handle_removed_element(state, el, &tag) {
        return;
    }

    // 2. Strip inline event handlers (`on*`), `ping`, `attributionsrc`, and
    //    neutralize inline `style="..."`.
    strip_universal_attrs(state, el);

    // 3. Tag-specific link/asset/frame/form/SVG rewriting.
    match tag.as_str() {
        "head" => {
            el.prepend("<link rel=\"icon\" href=\"data:,\">", ContentType::Html);
        }
        "meta" => handle_meta(state, el),
        "link" => handle_link(state, el),
        "a" | "area" => handle_anchor(state, el),
        "img" => handle_img_or_source(state, el, StaticResourceKind::Image, true),
        "source" => handle_img_or_source(state, el, StaticResourceKind::Media, false),
        "iframe" | "frame" => handle_frame(state, el),
        "form" => strip_external_attr(state, el, "action"),
        "button" | "input" => strip_external_attr(state, el, "formaction"),
        "video" => {
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Media, true);
            rewrite_or_strip_attr(state, el, "poster", StaticResourceKind::Image, false);
        }
        "audio" | "track" => {
            rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Media, false);
        }
        "use" | "image" | "feimage" => {
            rewrite_or_strip_attr(state, el, "href", StaticResourceKind::Image, false);
            rewrite_or_strip_attr(state, el, "xlink:href", StaticResourceKind::Image, false);
        }
        _ => {}
    }

    // Legacy `background` attribute on `<body>`/`<table>`/`<td>`.
    if el.get_attribute("background").is_some() {
        rewrite_or_strip_attr(state, el, "background", StaticResourceKind::Image, false);
    }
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
            if let Some(src) = el.get_attribute("src") {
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
            let ref_attr = el
                .get_attribute("data")
                .or_else(|| el.get_attribute("src"))
                .or_else(|| el.get_attribute("codebase"));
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
        _ => false,
    }
}

fn strip_universal_attrs(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let mut to_remove: Vec<String> = Vec::new();
    let mut ping_urls: Vec<String> = Vec::new();
    let mut inline_style: Option<String> = None;

    for attr in el.attributes() {
        let name = attr.name();
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on") && lower.len() > 2 {
            to_remove.push(name);
        } else if lower == "ping" {
            for token in attr.value().split_ascii_whitespace() {
                ping_urls.push(token.to_owned());
            }
            to_remove.push(name);
        } else if lower == "attributionsrc" {
            if !attr.value().trim().is_empty() {
                ping_urls.push(attr.value().trim().to_owned());
            }
            to_remove.push(name);
        } else if lower == "style" {
            inline_style = Some(attr.value());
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

    if let Some(css) = inline_style {
        let rewritten = {
            let mut guard = state.lock();
            let base = guard.effective_base.clone();
            let local_path = guard.local_path.clone();
            let ns = guard.ns.clone();
            let mut local_missing = MissingCollector::default();
            let out = rewrite_css_text(&css, &base, &local_path, &ns, &mut local_missing);
            for item in local_missing.into_vec() {
                guard.record_missing(item.url, item.kind, item.reason);
            }
            out
        };
        let _ = el.set_attribute("style", &rewritten);
    }
}

fn handle_meta(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let is_refresh = el
        .get_attribute("http-equiv")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"));
    if !is_refresh {
        return;
    }
    if let Some(content) = el.get_attribute("content")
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
    let rel_raw = el.get_attribute("rel").unwrap_or_default();
    let rels: Vec<String> = rel_raw
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    let href = el.get_attribute("href");

    if rels.iter().any(|r| r == "stylesheet") {
        let Some(raw_href) = href else {
            return;
        };
        let outcome = state
            .lock()
            .rewrite_ref(&raw_href, StaticResourceKind::Stylesheet, false);
        match outcome {
            RefOutcome::Keep => {}
            RefOutcome::Rewritten(rel) => {
                let _ = el.set_attribute("href", &rel);
            }
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {
                el.remove();
            }
        }
        return;
    }

    if rels
        .iter()
        .any(|r| matches!(r.as_str(), "icon" | "shortcut" | "apple-touch-icon"))
    {
        let Some(raw_href) = href else {
            return;
        };
        let outcome = state
            .lock()
            .rewrite_ref(&raw_href, StaticResourceKind::Image, false);
        match outcome {
            RefOutcome::Keep => {}
            RefOutcome::Rewritten(rel) => {
                let _ = el.set_attribute("href", &rel);
            }
            RefOutcome::Missing(_) | RefOutcome::ActiveRemoved => {
                el.remove();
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
    el.remove();
}

fn handle_anchor(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    let Some(raw_href) = el.get_attribute("href") else {
        return;
    };
    let outcome = state
        .lock()
        .rewrite_ref(&raw_href, StaticResourceKind::Document, true);
    match outcome {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => {
            let _ = el.set_attribute("href", &rel);
        }
        RefOutcome::Missing(url) => {
            el.remove_attribute("href");
            let _ = el.set_attribute("data-goodfetch-missing", &url);
            let _ = el.set_attribute("aria-disabled", "true");
            append_missing_badge(el, &url);
        }
        RefOutcome::ActiveRemoved => {
            el.remove_attribute("href");
            let _ = el.set_attribute("data-goodfetch-stripped", "active");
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
    if let Some(srcset) = el.get_attribute("srcset") {
        let rewritten = rewrite_srcset(state, &srcset, kind);
        if rewritten.is_empty() {
            el.remove_attribute("srcset");
        } else {
            let _ = el.set_attribute("srcset", &rewritten);
        }
    }
}

fn handle_frame(state: &Arc<Mutex<RewriteState>>, el: &mut Element<'_, '_>) {
    if let Some(srcdoc) = el.get_attribute("srcdoc") {
        let sanitized = {
            let (depth, sanitizer, doc_url, local_path, ns) = {
                let guard = state.lock();
                (
                    guard.depth,
                    guard.nested_sanitizer(),
                    guard.effective_base.clone(),
                    guard.local_path.clone(),
                    guard.ns.clone(),
                )
            };
            if depth >= MAX_SRCDOC_DEPTH {
                None
            } else {
                let mut nested_missing = MissingCollector::default();
                let out = sanitizer.rewrite_html_depth(
                    srcdoc.as_bytes(),
                    &doc_url,
                    &local_path,
                    &ns,
                    &mut nested_missing,
                    depth + 1,
                );
                let mut guard = state.lock();
                for item in nested_missing.into_vec() {
                    guard.record_missing(item.url, item.kind, item.reason);
                }
                Some(String::from_utf8_lossy(&out).into_owned())
            }
        };
        match sanitized {
            Some(clean) => {
                let _ = el.set_attribute("srcdoc", &clean);
            }
            None => el.remove_attribute("srcdoc"),
        }
    }

    rewrite_or_strip_attr(state, el, "src", StaticResourceKind::Frame, true);
}

fn rewrite_or_strip_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
    kind: StaticResourceKind,
    show_badge: bool,
) {
    let Some(raw) = el.get_attribute(attr_name) else {
        return;
    };
    let outcome = state.lock().rewrite_ref(&raw, kind, false);
    match outcome {
        RefOutcome::Keep => {}
        RefOutcome::Rewritten(rel) => {
            let _ = el.set_attribute(attr_name, &rel);
        }
        RefOutcome::Missing(url) => {
            el.remove_attribute(attr_name);
            let _ = el.set_attribute("data-goodfetch-missing", &url);
            if show_badge {
                append_missing_badge(el, &url);
            }
        }
        RefOutcome::ActiveRemoved => {
            el.remove_attribute(attr_name);
            let _ = el.set_attribute("data-goodfetch-stripped", "active");
        }
    }
}

fn strip_external_attr(
    state: &Arc<Mutex<RewriteState>>,
    el: &mut Element<'_, '_>,
    attr_name: &str,
) {
    let Some(raw) = el.get_attribute(attr_name) else {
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
    let _ = el.set_attribute("data-goodfetch-missing", &resolved);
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

fn split_next_srcset_candidate(input: &str) -> (&str, &str) {
    let bytes = input.as_bytes();
    let mut i = 0;
    // Skip URL (which for data: URIs may contain commas).
    let is_data = input.len() >= 5 && input[..5].eq_ignore_ascii_case("data:");
    if is_data {
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    while i < bytes.len() {
        if bytes[i] == b',' {
            return (&input[..i], input[i + 1..].trim_start());
        }
        i += 1;
    }
    (input, "")
}

fn append_missing_badge(el: &mut Element<'_, '_>, url: &str) {
    let escaped = escape_html(url);
    el.after(
        &format!(
            "<span class=\"goodfetch-missing-badge\" data-goodfetch-missing=\"{escaped}\">[missing: {escaped}]</span>"
        ),
        ContentType::Html,
    );
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn extract_meta_refresh_url(content: &str) -> Option<String> {
    let lower = content.to_ascii_lowercase();
    let idx = lower.find("url=")?;
    let raw = content[idx + 4..].trim();
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(raw)
        .trim();
    (!unquoted.is_empty()).then(|| unquoted.to_owned())
}

fn normalized_scheme(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect();
    let colon = cleaned.find(':')?;
    let scheme = &cleaned[..colon];
    if !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        Some(scheme.to_ascii_lowercase())
    } else {
        None
    }
}

fn is_dangerous_scheme(scheme: &str, raw: &str) -> bool {
    if matches!(scheme, "javascript" | "vbscript") {
        return true;
    }
    if scheme == "data" {
        let cleaned: String = raw.chars().filter(|c| !c.is_ascii_control()).collect();
        let after_colon = cleaned
            .split_once(':')
            .map_or("", |(_, rest)| rest.trim_start());
        let header = after_colon
            .split_once(',')
            .map_or(after_colon, |(meta, _)| meta)
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if header.is_empty() {
            return false; // `data:,` empty inert URI
        }
        let safe = matches!(
            header.as_str(),
            "image/png"
                | "image/jpeg"
                | "image/jpg"
                | "image/gif"
                | "image/webp"
                | "image/x-icon"
                | "image/vnd.microsoft.icon"
                | "font/woff2"
                | "font/woff"
                | "font/ttf"
                | "font/otf"
                | "application/font-woff"
                | "application/font-woff2"
        ) || header.starts_with("audio/")
            || header.starts_with("video/");
        return !safe;
    }
    false
}

#[cfg(test)]
mod tests;
