//! The formats a request names, read from one document: the interface every
//! tier calls with the document it holds, and the composition of the
//! main-content step and the converters behind it.

use std::fmt::{self, Debug, Formatter};

use crate::blocks::{PageLists, fit, text};
use crate::canonical::canonical_url;
use crate::contacts::contacts;
use crate::extractor::{Article, Chosen, Extractor, ExtractorIdentity};
use crate::light::light;
use crate::main_content::{main_content, main_text_length};
use crate::markdown::{markdown, markdown_with_markers};
use crate::passages::{
    self, CanonicalExtraction, DomMarkerMap, collect_and_redact_dom_markers,
    collect_article_page_markers, content_from_extraction_id, extraction_identity,
    has_marker_attr_hint, has_unavailable_attr_hint, links::number_markdown_links,
    redact_unavailable_nodes, resolve_in_canonical, source_sha256,
};
use crate::plan::{Demand, Plan, Reader};
use crate::references::{Head, References, assets, references};
use crate::shadow::compose_in_place;
use crate::structured_data::{json_ld, microdata};
use crate::tables::tables;
use dom_query::NodeRef;
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::{
    Asked, Contacts, FormatsRequest, HtmlFormat, HtmlKind, MainContent, MainContentSource,
    MarkdownContent, MarkdownFormat, MarkdownOptions, Metadata, MicrodataItem, PageFormats,
    PassageInvalidDetails, PassageRef, PassageSelection, Passages, ResolvedPassage, Table,
};
use url::Url;

/// A page's document as a tier serialized it: its HTML as text, decoded
/// already, its URL after redirects and its base URL (its first
/// `<base href>`, else its URL).
#[derive(Clone, Copy, Debug)]
pub struct Document<'a> {
    /// Its HTML.
    pub html: &'a str,
    /// Its URL.
    pub url: &'a str,
    /// Its base URL.
    pub base_url: &'a str,
    /// How it was serialized: as served, or from a browser's DOM.
    pub serialization: Serialization,
}

/// How a [`Document`]'s HTML was serialized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Serialization {
    /// As a site served it: a `<template shadowrootmode>` in it is the
    /// site's own markup.
    Served,
    /// From a browser's DOM as it stands, each shadow root, open or
    /// closed, serialized as a `<template shadowrootmode>` first in its
    /// host, beside the light tree `content()` serializes.
    Dom,
}

/// The Clean-up rules' cosmetic matcher (ADR 0047), area 5's, which a
/// call's [`Context`] carries: it takes out of a document's tree, in place,
/// the elements the cosmetic rules match, inside its shadow roots too (each
/// a `<template shadowrootmode>`).
pub trait CleanUp {
    /// Removes from `document`, the tree of the page at `url`, the elements
    /// the cosmetic rules match; whether it removed any.
    fn remove(&self, document: &ParsedHtml, url: &str) -> bool;

    /// Version digest identifying the Clean-up rules applied, if any (`#4864`).
    fn version(&self) -> Option<&str> {
        None
    }
}

/// What a call reads with beside its document: the Clean-up rules'
/// cosmetic matcher, when the page's rules are on, and the main-content
/// step `content.extractor` chose.
#[derive(Clone)]
pub struct Context<'a> {
    /// The cosmetic matcher applied before the main-content step and the
    /// Markdown converter, never to what reads the document as it stands;
    /// none applies no rule.
    pub clean_up: Option<&'a dyn CleanUp>,
    /// The main-content step.
    pub extractor: &'a dyn Extractor,
    /// Where the call's parses count (ADR 0140).
    pub work: CountedWork,
}

impl Default for Context<'_> {
    /// No Clean-up rule, and the default step, dom-smoothie.
    fn default() -> Self {
        Self {
            clean_up: None,
            extractor: Chosen::default().extractor(),
            work: CountedWork::default(),
        }
    }
}

impl Debug for Context<'_> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Context")
            .field("clean_up", &self.clean_up.is_some())
            .finish_non_exhaustive()
    }
}

/// The formats `request` names, read from `document`, and no other: a
/// document with no main content answers each format read from it empty
/// and `main_content: none`, never the whole page in its place.
pub fn formats(
    document: &Document<'_>,
    request: &FormatsRequest,
    context: &Context<'_>,
) -> PageFormats {
    measured_formats(document, request, context).formats
}

/// What one call read: its formats, and the length of the text of the
/// main content they were read from, as [`main_content_length`] measures
/// it.
#[derive(Debug)]
pub struct Measured {
    /// The formats the request names.
    pub formats: PageFormats,
    /// The length of the main content's text, in characters, white space
    /// aside, of the document as the Clean-up rules left it; 0 when it has
    /// none, and none when the request names no format read from it.
    pub main_content_length: Option<usize>,
}

/// The formats `request` names, read from `document` as [`formats`] reads
/// them, and the length of the main content they were read from, so that a
/// caller measuring what the Clean-up rules took of it (ADR 0047) runs no
/// second main-content step on the document they left.
///
/// Every format is read from at most one tree of the page (ADR 0138), its
/// readers in their order: those of the page as it stands (`html.raw`,
/// links, the head), streamed; the clean-up, in place; the readers of the
/// cleaned page as it stands (`html.cleaned`, images and media); its shadow
/// roots composed, in place; the readers of the whole page as a person
/// sees it (full Markdown, tables, structured data, contacts, the lists
/// "fit" compares); then the main-content step, which consumes the tree;
/// then the readers of its answer's tree (`html.main`, text, Markdown and
/// "fit"). The tree is serialized only for `html.cleaned`, and only when
/// the rules changed it.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: the formats read's one tree, for a caller that kept none of the page's"
)]
pub fn measured_formats(
    document: &Document<'_>,
    request: &FormatsRequest,
    context: &Context<'_>,
) -> Measured {
    measured(document, request, None, None, context, || {
        context.work.parse_html(Row::PageParses, document.html)
    })
    .expect("invariant: no resolve request cannot return a passage resolution error")
}

/// [`measured_formats`] with optional passage citation resolution (`#4864`) and
/// local passage selection/budgeting (`#4866`).
///
/// # Errors
///
/// Returns [`PassageInvalidDetails`] when `resolve` is `Some` and fails
/// verification against the observed source or effective extraction.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: the formats read's one tree, for a caller that kept none of the page's"
)]
pub fn measured_formats_with_options(
    document: &Document<'_>,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    context: &Context<'_>,
) -> Result<Measured, PassageInvalidDetails> {
    measured(document, request, resolve, selection, context, || {
        context.work.parse_html(Row::PageParses, document.html)
    })
}

/// [`measured_formats`] of `document` whose untouched tree, `kept`, a
/// caller keeps for other reads (a handler's page, spec #1577's #1918):
/// the formats that read a tree read a copy of it, on `F1.tree_copies`,
/// never a parse of the HTML, and `kept` stays as it was.
pub fn measured_formats_of(
    document: &Document<'_>,
    kept: &ParsedHtml,
    request: &FormatsRequest,
    context: &Context<'_>,
) -> Measured {
    measured(document, request, None, None, context, || {
        context.work.copy_tree(Row::PageTreeCopies, kept)
    })
    .expect("invariant: no resolve request cannot return a passage resolution error")
}

/// [`measured_formats_of`] with optional passage citation resolution (`#4864`)
/// and local passage selection/budgeting (`#4866`).
///
/// # Errors
///
/// Returns [`PassageInvalidDetails`] when `resolve` is `Some` and fails
/// verification against the observed source or effective extraction.
pub fn measured_formats_of_with_options(
    document: &Document<'_>,
    kept: &ParsedHtml,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    context: &Context<'_>,
) -> Result<Measured, PassageInvalidDetails> {
    measured(document, request, resolve, selection, context, || {
        context.work.copy_tree(Row::PageTreeCopies, kept)
    })
}

/// Resolves `citation` against an authorized caller-supplied `document` and
/// extraction `context` without network I/O or archiving (`#4864`).
///
/// # Errors
///
/// Returns [`PassageInvalidDetails`] when source bytes changed, extraction
/// rules or version differ, the UTF-8 byte range is invalid or bisects a
/// character, the range crosses unavailable content, or the excerpt differs.
pub fn resolve_passage(
    document: &Document<'_>,
    citation: &PassageRef,
    context: &Context<'_>,
) -> Result<ResolvedPassage, PassageInvalidDetails> {
    let measured = measured_formats_with_options(
        document,
        &FormatsRequest::default(),
        Some(citation),
        None,
        context,
    )?;
    Ok(measured
        .formats
        .resolved
        .expect("invariant: resolve=Some populates formats.resolved on Ok"))
}

/// [`measured_formats`], its one tree, when a reader reads one or the
/// rules run, from `tree_of`.
fn measured(
    document: &Document<'_>,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    context: &Context<'_>,
    tree_of: impl FnOnce() -> ParsedHtml,
) -> Result<Measured, PassageInvalidDetails> {
    let work = &context.work;
    let resolve_content = resolve.map(|citation| {
        content_from_extraction_id(&citation.extraction).unwrap_or(MarkdownContent::Main)
    });
    let wants_passages = request.passages.is_some() || selection.is_some();
    let mut plan = Plan::of(&Demand {
        formats: request,
        learning: false,
    });
    if wants_passages {
        plan.require_markdown(request.passages_content());
    }
    if let Some(slice) = resolve_content {
        plan.require_markdown(slice);
    }
    let clean_up = context.clean_up.filter(|_| plan.runs(Reader::CleanUp));
    let needs_canonical = wants_passages || resolve.is_some();
    let full_markdown = wants_slice(
        request,
        resolve_content,
        wants_passages,
        MarkdownContent::Full,
    );
    // One tree of the page, when a reader reads one or the rules run.
    let mut tree = (clean_up.is_some()
        || full_markdown
        || plan.runs(Reader::CleanedTree)
        || plan.runs(Reader::MainContent))
    .then(tree_of);
    let (cleaned, references, dom_markers, whole) = read_cleaned_tree(&TreeReadInput {
        document,
        request,
        plan,
        clean_up,
        tree: tree.as_ref(),
        full_markdown,
        resolve_content,
        wants_passages,
        needs_canonical,
        work,
    });
    let read_main = plan
        .runs(Reader::MainContent)
        .then(|| tree.take())
        .flatten()
        .map(|tree| main_content(tree, document.url, context.extractor, work));
    let main = read_main
        .as_ref()
        .and_then(Option::as_ref)
        .map(|(article, _, _)| article);
    let main_source = read_main.as_ref().map(|found| {
        found
            .as_ref()
            .map_or(MainContentSource::None, |(_, _, s)| *s)
    });
    let (markdown_out, passages_out, resolved_out) =
        build_markdown_and_passages(MarkdownPassagesInput {
            document_html: document.html,
            request,
            resolve,
            resolve_content,
            selection,
            main,
            main_source,
            lists: whole.lists.as_ref(),
            full: whole.full,
            dom_markers: dom_markers.as_ref(),
            clean_up_version: clean_up.and_then(CleanUp::version),
            extractor_identity: context.extractor.identity(),
            work,
        })?;
    let reports_main_content = request.reads_main_content()
        || (wants_passages && request.passages_content() != MarkdownContent::Full);
    let whole_outputs = WholeOutputs {
        tables: whole.tables,
        structured: whole.structured,
        contacts: whole.contacts,
    };
    let formats = assemble_formats(
        document,
        request,
        cleaned.as_deref(),
        references,
        whole_outputs,
        main,
        reports_main_content,
        read_main.as_ref().is_some_and(Option::is_some),
        (markdown_out, passages_out, resolved_out),
    );
    Ok(Measured {
        formats,
        main_content_length: read_main.map(|found| found.map_or(0, |(_, length, _)| length)),
    })
}

struct WholeOutputs {
    tables: Option<Vec<Table>>,
    structured: Option<(Vec<serde_json::Value>, Vec<MicrodataItem>)>,
    contacts: Option<Contacts>,
}

struct TreeReadInput<'a> {
    document: &'a Document<'a>,
    request: &'a FormatsRequest,
    plan: Plan,
    clean_up: Option<&'a dyn CleanUp>,
    tree: Option<&'a ParsedHtml>,
    full_markdown: bool,
    resolve_content: Option<MarkdownContent>,
    wants_passages: bool,
    needs_canonical: bool,
    work: &'a CountedWork,
}

fn read_cleaned_tree(
    input: &TreeReadInput<'_>,
) -> (Option<String>, References, Option<DomMarkerMap>, Whole) {
    let &TreeReadInput {
        document,
        request,
        plan,
        clean_up,
        tree,
        full_markdown,
        resolve_content,
        wants_passages,
        needs_canonical,
        work,
    } = input;
    let removed = match (clean_up, tree) {
        (Some(clean_up), Some(tree)) => clean_up.remove(tree, document.url),
        _ => false,
    };
    let (cleaned, references) = as_it_stands(document, request, plan, tree, removed);
    // The page as a person sees it: its shadow roots composed, in place, and
    // its text nodes merged as a parse of it would hold them.
    if let Some(tree) = tree
        && (compose_in_place(tree, work) || removed)
    {
        merge_texts(tree);
    }
    let dom_markers = if let Some(tree) = tree {
        if needs_canonical && has_marker_attr_hint(document.html) {
            collect_and_redact_dom_markers(tree).0
        } else {
            if has_unavailable_attr_hint(document.html) && redact_unavailable_nodes(tree) {
                merge_texts(tree);
            }
            None
        }
    } else {
        None
    };
    let whole = tree
        .map(|tree| {
            Whole::read(
                tree,
                request,
                full_markdown,
                resolve_content,
                wants_passages,
                dom_markers.as_ref(),
                document.base_url,
                work,
            )
        })
        .unwrap_or_default();
    (cleaned, references, dom_markers, whole)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal assembly helper keeping measured() below clippy's line limit"
)]
fn assemble_formats(
    document: &Document<'_>,
    request: &FormatsRequest,
    cleaned: Option<&str>,
    references: References,
    whole: WholeOutputs,
    main: Option<&Article>,
    reports_main_content: bool,
    has_main: bool,
    (markdown_out, passages_out, resolved_out): MarkdownPassagesOutput,
) -> PageFormats {
    let References {
        links,
        images,
        media,
        head,
    } = references;
    let main_html = request
        .html
        .filter(|format| format.kind() == HtmlKind::Main)
        .map(|_| main.map(Article::html).unwrap_or_default());
    let main_text = request.text.map(|Asked| {
        main.map(|article| text(article.nodes()))
            .unwrap_or_default()
    });
    PageFormats {
        url: document.url.to_owned(),
        base_url: document.base_url.to_owned(),
        main_content: reports_main_content.then_some(if has_main {
            MainContent::Found
        } else {
            MainContent::None
        }),
        markdown: markdown_out,
        html: request.html.map(|format| match format.kind() {
            HtmlKind::Raw => document.serialization.as_content(document.html),
            HtmlKind::Cleaned => document
                .serialization
                .as_content(cleaned.unwrap_or(document.html)),
            HtmlKind::Main => main_html.unwrap_or_default(),
        }),
        text: main_text,
        links: request.links.map(|Asked| links),
        images: request.images.map(|Asked| images),
        media: request.media.map(|Asked| media),
        tables: whole.tables,
        metadata: whole
            .structured
            .map(|(json_ld, microdata)| metadata(head, json_ld, microdata, document.base_url)),
        contacts: whole.contacts,
        passages: passages_out,
        resolved: resolved_out,
    }
}

struct MarkdownPassagesInput<'a> {
    document_html: &'a str,
    request: &'a FormatsRequest,
    resolve: Option<&'a PassageRef>,
    resolve_content: Option<MarkdownContent>,
    selection: Option<&'a PassageSelection>,
    main: Option<&'a Article>,
    main_source: Option<MainContentSource>,
    lists: Option<&'a PageLists>,
    full: Option<CanonicalExtraction>,
    dom_markers: Option<&'a DomMarkerMap>,
    clean_up_version: Option<&'a str>,
    extractor_identity: ExtractorIdentity,
    work: &'a CountedWork,
}

type MarkdownPassagesOutput = (Option<String>, Option<Passages>, Option<ResolvedPassage>);

fn wants_slice(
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
    needs_canonical: bool,
) -> CanonicalExtraction {
    if article.preserves_node_ids {
        if let Some(markers) = dom_markers {
            return markdown_with_markers(article.nodes(), markers);
        }
    } else if needs_canonical
        && let Some(article_markers) = collect_article_page_markers(article.root())
    {
        return markdown_with_markers(article.nodes(), &article_markers);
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
    main: Option<&Article>,
    lists: Option<&PageLists>,
    full: Option<CanonicalExtraction>,
    dom_markers: Option<&DomMarkerMap>,
    work: &CountedWork,
) -> CanonicalSlices {
    let canonical_main = wants_slice(
        request,
        resolve_content,
        wants_passages,
        MarkdownContent::Main,
    )
    .then(|| {
        main.map(|article| render_article_canonical(article, dom_markers, needs_canonical))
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
            render_article_canonical(article, dom_markers, needs_canonical)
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

fn build_markdown_and_passages(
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

/// What the readers of the page as it stands read: `html.cleaned`, its
/// serialization when the rules changed its tree, and the streaming pass's
/// links and head of the page as served, with the images and media of the
/// cleaned page, its shadow roots' templates included. When the rules
/// removed nothing the cleaned page is the page as served, which the one
/// streaming pass reads; else its images and media are read from its tree.
fn as_it_stands(
    document: &Document<'_>,
    request: &FormatsRequest,
    plan: Plan,
    tree: Option<&ParsedHtml>,
    removed: bool,
) -> (Option<String>, References) {
    let cleaned = tree
        .filter(|_| {
            removed
                && request
                    .html
                    .is_some_and(|format| format.kind() == HtmlKind::Cleaned)
        })
        .map(|tree| tree.html().to_string());
    let assets_read = plan.runs(Reader::CleanedAssets);
    let mut references = if plan.runs(Reader::Untouched) || (assets_read && !removed) {
        references(document.html, document.base_url)
    } else {
        References::default()
    };
    if let Some(tree) = tree.filter(|_| assets_read && removed) {
        (references.images, references.media) = assets(tree, document.base_url);
    }
    (cleaned, references)
}

/// What the readers of the whole page as a person sees it read, before
/// the main-content step consumes its tree.
#[derive(Default)]
struct Whole {
    /// Its Markdown (and tracked page/unavailable spans when requested), of its whole body.
    full: Option<CanonicalExtraction>,
    tables: Option<Vec<Table>>,
    /// Its JSON-LD and microdata.
    structured: Option<(Vec<serde_json::Value>, Vec<MicrodataItem>)>,
    contacts: Option<Contacts>,
    /// The lists "fit" compares the main content's to.
    lists: Option<PageLists>,
}

impl Whole {
    /// What `request` reads of `tree`, the page whose base URL is
    /// `base_url`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal whole-tree reader mirroring TreeReadInput fields"
    )]
    fn read(
        tree: &ParsedHtml,
        request: &FormatsRequest,
        full_markdown: bool,
        resolve_content: Option<MarkdownContent>,
        wants_passages: bool,
        dom_markers: Option<&DomMarkerMap>,
        base_url: &str,
        work: &CountedWork,
    ) -> Self {
        let asks_fit = wants_slice(
            request,
            resolve_content,
            wants_passages,
            MarkdownContent::Fit,
        );
        Self {
            full: full_markdown.then(|| {
                tree.body()
                    .map(|body| match dom_markers {
                        Some(markers) => markdown_with_markers(body.children_it(false), markers),
                        None => CanonicalExtraction {
                            markdown: markdown(body.children_it(false)),
                            page_spans: Vec::new(),
                            unavailable_ranges: Vec::new(),
                        },
                    })
                    .unwrap_or_default()
            }),
            tables: request.tables.map(|Asked| tables(tree, work)),
            structured: request
                .metadata
                .map(|Asked| (json_ld(tree), microdata(tree, base_url))),
            contacts: request.contacts.map(|Asked| contacts(tree, base_url)),
            lists: asks_fit.then(|| PageLists::of(tree, base_url, work)),
        }
    }
}

/// Merges each run of adjacent text nodes of `tree` into one, as a parse of
/// its serialization holds them, once a removal or a composition left some
/// side by side; by hand, as a page's tree can be deeper than a thread's
/// stack allows a recursion.
fn merge_texts(tree: &ParsedHtml) {
    let mut next = vec![tree.root()];
    while let Some(node) = next.pop() {
        let mut previous: Option<NodeRef<'_>> = None;
        for child in node.children_it(false).collect::<Vec<_>>() {
            if child.is_text() {
                if let Some(text) = previous.filter(NodeRef::is_text) {
                    let joined = format!("{}{}", text.text(), child.text());
                    text.set_text(joined);
                    child.remove_from_parent();
                    continue;
                }
            } else if child.is_element() {
                next.push(child);
            }
            previous = Some(child);
        }
    }
}

/// The document's metadata: its head's, read by the streaming pass, and
/// its structured data, read from its tree, its canonical URL resolved
/// against `base_url`.
fn metadata(
    head: Head,
    json_ld: Vec<serde_json::Value>,
    microdata: Vec<MicrodataItem>,
    base_url: &str,
) -> Metadata {
    let Head {
        title,
        description,
        canonical,
        lang,
        open_graph,
        twitter,
        meta,
    } = head;
    let canonical = canonical.and_then(|href| {
        Url::parse(base_url)
            .ok()
            .and_then(|base| canonical_url(&href, &base))
            .map(String::from)
    });
    Metadata {
        title,
        description,
        canonical,
        lang,
        open_graph,
        twitter,
        json_ld,
        microdata,
        meta,
    }
}

impl Serialization {
    /// `html`, serialized this way, as `content()` returns it: the `raw`
    /// kind of the `html` format.
    #[must_use]
    pub fn as_content(self, html: &str) -> String {
        match self {
            Self::Served => html.to_owned(),
            Self::Dom => light(html),
        }
    }
}

/// The length of the text of the main content `extractor` finds in
/// `document`, white space aside, in characters, its shadow roots' text
/// included; 0 when it has none: how a caller measures exactly what
/// extraction-side removal took of it (ADR 0047's share under
/// `extraction.removal_share: exact`), at the cost of one parse and one run
/// of the step, on `F1.share_readability_runs`.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: ADR 0047's exact share, one parse more only under `extraction.removal_share: exact`"
)]
pub fn main_content_length(
    document: &Document<'_>,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> usize {
    main_length(
        work.parse_html(Row::PageParses, document.html),
        document,
        extractor,
        work,
    )
}

/// [`main_content_length`] of `document` whose untouched tree, `kept`, a
/// caller keeps for other reads: it reads a copy of it, on
/// `F1.tree_copies`, never a parse of the HTML.
pub fn main_content_length_of(
    document: &Document<'_>,
    kept: &ParsedHtml,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> usize {
    main_length(
        work.copy_tree(Row::PageTreeCopies, kept),
        document,
        extractor,
        work,
    )
}

/// [`main_content_length`] read on `tree`, the page's tree, which it
/// consumes.
fn main_length(
    tree: ParsedHtml,
    document: &Document<'_>,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> usize {
    if compose_in_place(&tree, work) {
        merge_texts(&tree);
    }
    main_text_length(tree, document.url, extractor, work)
}

/// The fuzz target of the HTML entry point (ADR 0067): reads `data` as a
/// document's HTML, lossily decoded, with every format asked, and then its
/// Markdown of the whole body, which writes the page's own tree where "fit"
/// writes the main content's. It panics only on a bug.
pub fn fuzz_formats(data: &[u8]) {
    let html = String::from_utf8_lossy(data);
    let document = Document {
        html: &html,
        url: "https://fuzz.test/page",
        base_url: "https://fuzz.test/page",
        serialization: Serialization::Dom,
    };
    let request = FormatsRequest {
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
            numbered_links: false,
        })),
        html: Some(HtmlFormat::Asked(Asked)),
        text: Some(Asked),
        links: Some(Asked),
        images: Some(Asked),
        media: Some(Asked),
        tables: Some(Asked),
        metadata: Some(Asked),
        contacts: Some(Asked),
        passages: None,
    };
    let _ = formats(&document, &request, &Context::default());
    let full = FormatsRequest {
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Full,
            numbered_links: false,
        })),
        ..FormatsRequest::default()
    };
    let _ = formats(&document, &full, &Context::default());
    let _ = light(&html);
}

#[cfg(test)]
mod tests;
