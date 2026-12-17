//! HTML5 DOM (`html5ever`/`dom_query`), standalone SVG XML (`quick-xml`),
//! CSS, and `srcdoc` sanitizer and local-link rewriter (#4867).
//!
//! `DocumentKind::Html` parses retained HTML through the workspace's
//! depth-bounded WHATWG HTML5 tree builder (`CountedWork::parse_html`),
//! strips active code, comments/PIs, Declarative Shadow DOM attributes, and
//! automatic network references, sanitizes `<template>` contents and nested
//! `<iframe srcdoc>`, and neutralizes raw `<` inside HTML `<style>` so
//! serialization is reparse-idempotent against mXSS. `DocumentKind::Svg`
//! streams standalone XML/SVG through `quick-xml`, dropping DTDs/PIs/comments/
//! active subtrees and failing closed to an inert `<svg/>` on ill-formed XML.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::foxhound::static_export::{
    StaticMissingReason, StaticMissingResource, StaticResourceKind,
};

use super::BuildFailure;
use super::namespace::{Namespace, relative_link, resolve_url};

mod css;
mod html;
mod markup;
mod svg;

pub(super) use css::rewrite_css_text;
use markup::{is_dangerous_scheme, normalized_scheme, split_next_srcset_candidate};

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

/// Reusable HTML/SVG/CSS sanitizer backed by `CountedWork` (ADR 0140).
#[derive(Debug)]
pub(super) struct HtmlSanitizer {
    work: CountedWork,
}

impl HtmlSanitizer {
    /// Creates a sanitizer that records HTML parses on `work`.
    pub(super) fn new(work: &CountedWork) -> Self {
        Self { work: work.clone() }
    }

    pub(super) fn work(&self) -> &CountedWork {
        &self.work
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
    pub(super) fn rewrite_document_depth(
        &self,
        input: &[u8],
        doc_url: &str,
        local_path: &str,
        ns: &Arc<Namespace>,
        doc_kind: DocumentKind,
        missing: &mut MissingCollector,
        depth: usize,
    ) -> Result<Vec<u8>, BuildFailure> {
        match doc_kind {
            DocumentKind::Html => {
                html::rewrite_html_document(self, input, doc_url, local_path, ns, missing, depth)
            }
            DocumentKind::Svg => Ok(svg::rewrite_svg_document(
                self, input, doc_url, local_path, ns, missing, depth,
            )),
        }
    }
}

/// Outcome of resolving and classifying one URL-bearing attribute value.
pub(super) enum RefOutcome {
    Keep,
    Rewritten(String),
    Missing(String),
    ActiveRemoved,
}

/// Mutable per-document rewriting context shared by HTML and SVG passes.
pub(super) struct RewriteContext<'a> {
    pub(super) effective_base: String,
    pub(super) local_path: &'a str,
    pub(super) ns: &'a Arc<Namespace>,
    pub(super) missing: &'a mut MissingCollector,
    pub(super) sanitizer: &'a HtmlSanitizer,
    pub(super) depth: usize,
}

impl RewriteContext<'_> {
    pub(super) fn record_missing(
        &mut self,
        url: String,
        kind: StaticResourceKind,
        reason: StaticMissingReason,
    ) {
        self.missing.record(url, self.local_path, kind, reason);
    }

    pub(super) fn record_resolved(
        &mut self,
        raw: &str,
        kind: StaticResourceKind,
        reason: StaticMissingReason,
    ) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let resolved = resolve_url(&self.effective_base, trimmed)
            .map_or_else(|| trimmed.to_owned(), |(u, _)| u);
        self.record_missing(resolved, kind, reason);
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
            let rel = relative_link(self.local_path, target_path, fragment.as_deref());
            RefOutcome::Rewritten(rel)
        } else {
            let final_url = self.ns.resolve_final(&resolved);
            let reason = self.missing_reason_for(&resolved);
            self.record_missing(final_url.clone(), kind, reason);
            RefOutcome::Missing(final_url)
        }
    }

    pub(super) fn rewrite_css(&mut self, css: &str) -> String {
        rewrite_css_text(
            css,
            &self.effective_base,
            self.local_path,
            self.ns,
            self.missing,
        )
    }

    pub(super) fn record_stripped_srcset(&mut self, srcset: &str, kind: StaticResourceKind) {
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
            self.record_resolved(
                url_part,
                kind,
                StaticMissingReason::ExternalReferenceStripped,
            );
        }
    }

    pub(super) fn rewrite_srcset(&mut self, srcset: &str, kind: StaticResourceKind) -> String {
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
            match self.rewrite_ref(url_part, kind, false, true) {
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

    pub(super) fn sanitize_srcdoc(&mut self, srcdoc: &str) -> Result<Option<String>, BuildFailure> {
        if self.depth >= MAX_SRCDOC_DEPTH {
            return Ok(None);
        }
        let base = self.effective_base.clone();
        let out = self.sanitizer.rewrite_document_depth(
            srcdoc.as_bytes(),
            &base,
            self.local_path,
            self.ns,
            DocumentKind::Html,
            self.missing,
            self.depth + 1,
        )?;
        Ok(Some(String::from_utf8_lossy(&out).into_owned()))
    }
}

#[cfg(test)]
mod tests;
