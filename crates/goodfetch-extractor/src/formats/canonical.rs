//! Canonical Markdown slice construction, passage extraction, and citation
//! resolution helpers for [`super`].

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::page::{
    FormatsRequest, MainContentSource, MarkdownContent, PassageInvalidDetails, PassageRef,
    PassageSelection, Passages, ResolvedPassage,
};

use crate::blocks::{PageLists, fit};
use crate::extractor::{Article, ExtractorIdentity};
use crate::markdown::{markdown, markdown_with_markers};
use crate::passages::{
    self, CanonicalExtraction, DetachedMarkers, DomMarkerMap, append_unlocalized_unavailable,
    extraction_identity, links::number_markdown_links, prepare_detached_markers,
    resolve_in_canonical, source_sha256,
};

pub(super) struct MarkdownPassagesInput<'a> {
    pub(super) document_html: &'a str,
    pub(super) request: &'a FormatsRequest,
    pub(super) resolve: Option<&'a PassageRef>,
    pub(super) resolve_content: Option<MarkdownContent>,
    pub(super) selection: Option<&'a PassageSelection>,
    pub(super) main: Option<&'a mut Article>,
    pub(super) main_source: Option<MainContentSource>,
    pub(super) lists: Option<&'a PageLists>,
    pub(super) full: Option<CanonicalExtraction>,
    pub(super) dom_markers: Option<&'a DomMarkerMap>,
    pub(super) clean_up_version: Option<&'a str>,
    pub(super) extractor_identity: ExtractorIdentity,
    pub(super) work: &'a CountedWork,
}

pub(super) type MarkdownPassagesOutput =
    (Option<String>, Option<Passages>, Option<ResolvedPassage>);

pub(super) fn wants_slice(
    request: &FormatsRequest,
    resolve_content: Option<MarkdownContent>,
    wants_passages: bool,
    slice: MarkdownContent,
) -> bool {
    request.markdown.is_some_and(|f| f.content() == slice)
        || (wants_passages && request.passages_content() == slice)
        || resolve_content == Some(slice)
}

struct CanonicalSlices {
    main: Option<CanonicalExtraction>,
    fit: Option<CanonicalExtraction>,
    full: Option<CanonicalExtraction>,
}

impl CanonicalSlices {
    fn get(&self, slice: MarkdownContent) -> Option<&CanonicalExtraction> {
        match slice {
            MarkdownContent::Main => self.main.as_ref(),
            MarkdownContent::Full => self.full.as_ref(),
            MarkdownContent::Fit => self.fit.as_ref(),
        }
    }

    fn slot_mut(&mut self, slice: MarkdownContent) -> &mut Option<CanonicalExtraction> {
        match slice {
            MarkdownContent::Main => &mut self.main,
            MarkdownContent::Full => &mut self.full,
            MarkdownContent::Fit => &mut self.fit,
        }
    }
}

fn render_article_canonical(
    article: &Article,
    dom_markers: Option<&DomMarkerMap>,
    detached: Option<&DetachedMarkers>,
) -> CanonicalExtraction {
    if article.preserves_node_ids {
        if let Some(markers) = dom_markers {
            return markdown_with_markers(article.nodes(), markers);
        }
    } else if let Some(detached) = detached {
        let mut canonical = match &detached.markers {
            Some(markers) => markdown_with_markers(article.nodes(), markers),
            None => CanonicalExtraction {
                markdown: markdown(article.nodes()),
                page_spans: Vec::new(),
                unavailable_ranges: Vec::new(),
            },
        };
        append_unlocalized_unavailable(&mut canonical, &detached.unlocalized);
        return canonical;
    }
    CanonicalExtraction {
        markdown: markdown(article.nodes()),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal slice builder sharing already-collected DOM state"
)]
fn build_canonical_slices(
    request: &FormatsRequest,
    resolve_content: Option<MarkdownContent>,
    wants_passages: bool,
    needs_canonical: bool,
    mut main: Option<&mut Article>,
    lists: Option<&PageLists>,
    full: Option<CanonicalExtraction>,
    dom_markers: Option<&DomMarkerMap>,
    work: &CountedWork,
) -> CanonicalSlices {
    let detached = if needs_canonical
        && let Some(article) = main.as_deref_mut()
        && !article.preserves_node_ids
    {
        Some(prepare_detached_markers(article, dom_markers))
    } else {
        None
    };
    let main = main.as_deref();
    let canonical_main = wants_slice(
        request,
        resolve_content,
        wants_passages,
        MarkdownContent::Main,
    )
    .then(|| {
        main.map(|article| render_article_canonical(article, dom_markers, detached.as_ref()))
            .unwrap_or_default()
    });
    let canonical_fit = wants_slice(
        request,
        resolve_content,
        wants_passages,
        MarkdownContent::Fit,
    )
    .then(|| match (main, lists) {
        (Some(article), Some(lists)) if fit(article, lists, work) => {
            render_article_canonical(article, dom_markers, detached.as_ref())
        }
        _ => CanonicalExtraction::default(),
    });
    CanonicalSlices {
        main: canonical_main,
        fit: canonical_fit,
        full,
    }
}

fn render_requested_markdown(
    request: &FormatsRequest,
    slices: &mut CanonicalSlices,
    passages_slice: Option<MarkdownContent>,
    resolve_slice: Option<MarkdownContent>,
) -> Option<String> {
    request.markdown.map(|format| {
        let slice = format.content();
        let still_needed = passages_slice == Some(slice) || resolve_slice == Some(slice);
        if format.numbered_links() {
            let raw = slices.get(slice).map_or("", |c| c.markdown.as_str());
            number_markdown_links(raw)
        } else {
            let slot = slices.slot_mut(slice);
            if still_needed {
                slot.as_ref()
                    .map(|c| c.markdown.clone())
                    .unwrap_or_default()
            } else {
                slot.take().map(|c| c.markdown).unwrap_or_default()
            }
        }
    })
}

pub(super) fn build_markdown_and_passages(
    input: MarkdownPassagesInput<'_>,
) -> Result<MarkdownPassagesOutput, PassageInvalidDetails> {
    let MarkdownPassagesInput {
        document_html,
        request,
        resolve,
        resolve_content,
        selection,
        main,
        main_source,
        lists,
        full,
        dom_markers,
        clean_up_version,
        extractor_identity,
        work,
    } = input;

    let wants_passages = request.passages.is_some() || selection.is_some();
    let needs_canonical = wants_passages || resolve.is_some();
    let mut slices = build_canonical_slices(
        request,
        resolve_content,
        wants_passages,
        needs_canonical,
        main,
        lists,
        full,
        dom_markers,
        work,
    );

    // Fast path for ordinary F1 reads: move the owned Markdown String directly
    // with zero extra allocation or clone.
    if !needs_canonical {
        let markdown_out = render_requested_markdown(request, &mut slices, None, None);
        return Ok((markdown_out, None, None));
    }

    let passages_slice = wants_passages.then(|| request.passages_content());
    let resolve_slice = resolve.map(|_| resolve_content.unwrap_or(MarkdownContent::Main));
    let markdown_out =
        render_requested_markdown(request, &mut slices, passages_slice, resolve_slice);

    let source_digest = source_sha256(document_html.as_bytes());
    let identity_for = |slice: MarkdownContent| {
        let src = match slice {
            MarkdownContent::Full => MainContentSource::Full,
            MarkdownContent::Main | MarkdownContent::Fit => {
                main_source.unwrap_or(MainContentSource::None)
            }
        };
        extraction_identity(extractor_identity.clone(), slice, clean_up_version, src)
    };
    let empty_canonical = CanonicalExtraction::default();

    let passages_out = passages_slice.map(|slice| {
        let canonical = slices.get(slice).unwrap_or(&empty_canonical);
        passages::extract_passages_with_selection(
            canonical,
            source_digest.clone(),
            identity_for(slice),
            selection,
        )
    });

    let resolved_out = match (resolve, resolve_slice) {
        (Some(citation), Some(slice)) => {
            let canonical = slices.get(slice).unwrap_or(&empty_canonical);
            Some(resolve_in_canonical(
                citation,
                canonical,
                &source_digest,
                identity_for(slice),
            )?)
        }
        _ => None,
    };

    Ok((markdown_out, passages_out, resolved_out))
}
