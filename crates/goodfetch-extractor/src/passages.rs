//! Passage extraction, citations, and resolution (spec #4757, ticket #4864):
//! computes source SHA-256, versioned extraction identity, heading hierarchies,
//! half-open UTF-8 byte ranges, multi-page and unavailable-content spans, and
//! deterministic citation verification strictly before link numbering, ranking,
//! or added context.
//!
//! Only runs when explicitly requested: plain Markdown output performs zero
//! hashing, segmentation, link numbering, or tokenizer work.

pub mod links;
pub mod selection;

use dom_query::{NodeData, NodeRef};
use goodfetch_counted_work::ParsedHtml;
use goodfetch_protocol::page::{
    ExtractionIdentity, MainContentSource, MarkdownContent, Passage, PassageInvalidDetails,
    PassageKind, PassageRef, PassageRejectionReason, PassageSelection, Passages, RangeUnit,
    ResolvedPassage, UnavailableRange,
};
use sha2::{Digest as _, Sha256};

use crate::extractor::ExtractorIdentity;
use crate::markdown::markdown;

/// Version of Goodfetch's passage segmentation and Markdown citation rules.
/// Changing this constant invalidates citations independently of source changes.
pub const PASSAGE_RULES_VERSION: &str = "1";

/// One page of a structured multi-page document (for example from a Foxhound
/// file reader, `#4757` / `#4865`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentPage<'a> {
    /// A readable page with its 1-based page number and canonical Markdown or HTML text.
    Available {
        /// 1-based page number.
        page: u32,
        /// Canonical Markdown content for this page.
        markdown: &'a str,
    },
    /// An unavailable page (for example unreadable scan or redacted page).
    Unavailable {
        /// 1-based page number.
        page: u32,
        /// Human-readable reason this page is unavailable.
        reason: &'a str,
    },
}

/// A byte span belonging to one 1-based page inside canonical Markdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageByteSpan {
    /// 1-based page number.
    pub page: u32,
    /// Inclusive UTF-8 byte offset.
    pub start: usize,
    /// Exclusive UTF-8 byte offset.
    pub end: usize,
}

/// Canonical extracted Markdown together with optional multi-page byte spans and
/// unavailable ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CanonicalExtraction {
    /// Canonical unnumbered Markdown text.
    pub markdown: String,
    /// Page spans in ascending byte order (empty for non-paginated HTML).
    pub page_spans: Vec<PageByteSpan>,
    /// Unavailable spans in ascending byte order (empty when all content is available).
    pub unavailable_ranges: Vec<UnavailableRange>,
}

/// Lowercase hex SHA-256 of the observed source document bytes.
#[must_use]
pub fn source_sha256(source: &[u8]) -> String {
    let digest = Sha256::digest(source);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Builds the canonical [`ExtractionIdentity`] for an extraction run.
#[must_use]
pub fn extraction_identity(
    extractor: ExtractorIdentity,
    content: MarkdownContent,
    clean_up_version: Option<&str>,
    main_content_source: MainContentSource,
) -> ExtractionIdentity {
    let content_str = match content {
        MarkdownContent::Main => "main",
        MarkdownContent::Full => "full",
        MarkdownContent::Fit => "fit",
    };
    let readability = match content {
        MarkdownContent::Full => "none",
        MarkdownContent::Main | MarkdownContent::Fit => extractor.readability.as_ref(),
    };
    let clean = clean_up_version.unwrap_or("none");
    let id = format!(
        "{}@{}|{content_str}|{readability}|rules:{PASSAGE_RULES_VERSION}|clean:{clean}",
        extractor.name, extractor.version
    );
    ExtractionIdentity {
        id,
        extractor: extractor.name.into_owned(),
        extractor_version: extractor.version.into_owned(),
        content,
        readability: readability.to_owned(),
        rules_version: PASSAGE_RULES_VERSION.to_owned(),
        clean_up_version: clean_up_version.map(str::to_owned),
        main_content_source,
    }
}

/// Parses the [`MarkdownContent`] slice encoded in an [`ExtractionIdentity::id`].
#[must_use]
pub fn content_from_extraction_id(extraction_id: &str) -> Option<MarkdownContent> {
    let mut parts = extraction_id.split('|');
    let _extractor = parts.next()?;
    match parts.next()? {
        "main" => Some(MarkdownContent::Main),
        "full" => Some(MarkdownContent::Full),
        "fit" => Some(MarkdownContent::Fit),
        _ => None,
    }
}

/// Builds a [`CanonicalExtraction`] from a slice of structured [`DocumentPage`]s
/// (for file-reader multi-page documents with available and unavailable pages).
#[must_use]
pub fn canonical_from_pages(pages: &[DocumentPage<'_>]) -> CanonicalExtraction {
    let mut out = String::new();
    let mut page_spans = Vec::new();
    let mut unavailable_ranges = Vec::new();

    for entry in pages {
        match *entry {
            DocumentPage::Available { page, markdown } => {
                let trimmed = markdown.trim_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    continue;
                }
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                let start = out.len();
                out.push_str(trimmed);
                let end = out.len();
                page_spans.push(PageByteSpan { page, start, end });
            }
            DocumentPage::Unavailable { page, reason } => {
                let marker_pos = out.len();
                unavailable_ranges.push(UnavailableRange {
                    start: marker_pos as u64,
                    end: marker_pos as u64,
                    unit: RangeUnit::Utf8Bytes,
                    page: Some(page),
                    reason: reason.to_owned(),
                });
            }
        }
    }
    if !out.is_empty() {
        out.push('\n');
    }

    CanonicalExtraction {
        markdown: out,
        page_spans,
        unavailable_ranges,
    }
}

/// Raw page marker collected from a parsed DOM tree before the main-content
/// step consumes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RawPageMarker {
    Available {
        page: u32,
        markdown: String,
    },
    Unavailable {
        page: u32,
        reason: String,
        markdown: String,
    },
}

/// Collects page-annotated sections (`data-goodfetch-page` / `data-page`) and
/// unavailable page markers (`data-goodfetch-unavailable` / `data-page-unavailable`)
/// directly from an already-parsed DOM tree without compiling CSS selectors or
/// re-parsing HTML. Returns an empty vector when the tree carries no page markers.
pub(crate) fn collect_page_markers(tree: &ParsedHtml) -> Vec<RawPageMarker> {
    let Some(body) = tree.body() else {
        return Vec::new();
    };
    let mut markers = Vec::new();
    let mut stack: Vec<NodeRef<'_>> = body.children_it(true).collect();

    while let Some(node) = stack.pop() {
        if !node.is_element() {
            continue;
        }
        if let Some((page, unavailable)) = page_marker_attrs(node) {
            let rendered = markdown(node.children_it(false));
            match unavailable {
                Some(reason) => markers.push(RawPageMarker::Unavailable {
                    page,
                    reason,
                    markdown: rendered,
                }),
                None => markers.push(RawPageMarker::Available {
                    page,
                    markdown: rendered,
                }),
            }
            // Do not descend inside a page section for nested page markers.
            continue;
        }
        stack.extend(node.children_it(true));
    }

    markers
}

/// Aligns collected DOM [`RawPageMarker`]s onto `canonical_markdown` in
/// ascending document order so both `full` and `main`/`fit` extractions retain
/// exact per-page byte spans and unavailable-page boundaries.
pub(crate) fn align_page_markers(
    canonical_markdown: String,
    markers: &[RawPageMarker],
) -> CanonicalExtraction {
    if markers.is_empty() {
        return CanonicalExtraction {
            markdown: canonical_markdown,
            page_spans: Vec::new(),
            unavailable_ranges: Vec::new(),
        };
    }

    let mut page_spans = Vec::new();
    let mut unavailable_ranges = Vec::new();
    let mut cursor = 0usize;

    for marker in markers {
        match marker {
            RawPageMarker::Unavailable {
                page,
                reason,
                markdown,
            } => {
                if let Some((start, end)) =
                    align_markdown_span(&canonical_markdown, cursor, markdown)
                {
                    unavailable_ranges.push(UnavailableRange {
                        start: start as u64,
                        end: end as u64,
                        unit: RangeUnit::Utf8Bytes,
                        page: Some(*page),
                        reason: reason.clone(),
                    });
                    cursor = end;
                } else {
                    let pos = cursor as u64;
                    unavailable_ranges.push(UnavailableRange {
                        start: pos,
                        end: pos,
                        unit: RangeUnit::Utf8Bytes,
                        page: Some(*page),
                        reason: reason.clone(),
                    });
                }
            }
            RawPageMarker::Available { page, markdown } => {
                if let Some((start, end)) =
                    align_markdown_span(&canonical_markdown, cursor, markdown)
                {
                    page_spans.push(PageByteSpan {
                        page: *page,
                        start,
                        end,
                    });
                    cursor = end;
                }
            }
        }
    }

    CanonicalExtraction {
        markdown: canonical_markdown,
        page_spans,
        unavailable_ranges,
    }
}

fn align_markdown_span(
    canonical_markdown: &str,
    cursor: usize,
    section_markdown: &str,
) -> Option<(usize, usize)> {
    let trimmed = section_markdown.trim_matches(['\r', '\n']);
    if trimmed.is_empty() || cursor >= canonical_markdown.len() {
        return None;
    }
    if let Some(rel) = canonical_markdown[cursor..].find(trimmed) {
        let start = cursor + rel;
        return Some((start, start + trimmed.len()));
    }
    // Fallback line-by-line alignment when an extractor altered spacing
    // or dropped boilerplate inside a page section.
    let mut page_start: Option<usize> = None;
    let mut page_end = cursor;
    let mut scan = cursor;
    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rel) = canonical_markdown[scan..].find(line) {
            let start = scan + rel;
            let end = start + line.len();
            page_start.get_or_insert(start);
            page_end = end;
            scan = end;
        }
    }
    page_start.map(|start| (start, page_end))
}

fn page_marker_attrs(node: NodeRef<'_>) -> Option<(u32, Option<String>)> {
    node.query(|n| {
        let NodeData::Element(el) = &n.data else {
            return None;
        };
        let mut page: Option<u32> = None;
        let mut unavailable: Option<String> = None;
        for attr in &el.attrs {
            match attr.name.local.as_ref() {
                "data-goodfetch-page" | "data-page" => {
                    page = attr.value.trim().parse::<u32>().ok().filter(|&p| p >= 1);
                }
                "data-goodfetch-unavailable" | "data-page-unavailable" => {
                    let text = attr.value.trim();
                    let reason = if text.is_empty() || text.eq_ignore_ascii_case("true") {
                        "content unavailable".to_owned()
                    } else {
                        text.to_owned()
                    };
                    unavailable = Some(reason);
                }
                _ => {}
            }
        }
        page.map(|p| (p, unavailable))
    })
    .flatten()
}

/// One segmented Markdown block with exact UTF-8 byte offsets and heading ancestry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SegmentedBlock {
    pub(crate) kind: PassageKind,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) heading_path: Vec<String>,
    pub(crate) heading_lines: Vec<String>,
    pub(crate) page: Option<u32>,
}

/// Extracts [`Passages`] with verifiable [`PassageRef`] citations from a
/// [`CanonicalExtraction`], observed `source_sha256`, and [`ExtractionIdentity`].
#[must_use]
pub fn extract_passages(
    canonical: &CanonicalExtraction,
    source_digest: String,
    extraction: ExtractionIdentity,
) -> Passages {
    extract_passages_with_selection(canonical, source_digest, extraction, None)
}

/// Like [`extract_passages`], optionally applying local ranking and token
/// budgeting (`#4866`). When `selection` is `None`, performs zero ranking,
/// chunking, or tokenization work.
#[must_use]
pub fn extract_passages_with_selection(
    canonical: &CanonicalExtraction,
    source_digest: String,
    extraction: ExtractionIdentity,
    selection: Option<&PassageSelection>,
) -> Passages {
    let blocks = segment_markdown(&canonical.markdown, &canonical.page_spans);
    let entries: Vec<selection::PassageEntry> = blocks
        .into_iter()
        .filter(|block| {
            find_overlapping_unavailable(block.start, block.end, &canonical.unavailable_ranges)
                .is_none()
        })
        .map(|block| {
            let excerpt = canonical.markdown[block.start..block.end].to_owned();
            let citation = PassageRef {
                source_sha256: source_digest.clone(),
                extraction: extraction.id.clone(),
                start: block.start as u64,
                end: block.end as u64,
                unit: RangeUnit::Utf8Bytes,
                page: block.page,
                excerpt: Some(excerpt.clone()),
            };
            selection::PassageEntry {
                passage: Passage {
                    citation,
                    kind: block.kind,
                    heading_path: block.heading_path,
                    page: block.page,
                    excerpt,
                    score: None,
                },
                heading_lines: block.heading_lines,
            }
        })
        .collect();

    let (passages, chunks, budget) = match selection {
        Some(selection) => selection::apply_selection(&canonical.markdown, entries, selection),
        None => (
            entries.into_iter().map(|entry| entry.passage).collect(),
            Vec::new(),
            None,
        ),
    };

    Passages {
        source_sha256: source_digest,
        extraction,
        passages,
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        chunks,
        budget,
    }
}

/// Resolves `citation` against `canonical`, `actual_source_sha256`, and
/// `actual_extraction`.
///
/// # Errors
///
/// Returns [`PassageInvalidDetails`] naming the exact typed rejection reason
/// when source bytes changed, extraction rules or version differ, the UTF-8
/// byte range is invalid or bisects a character, the range overlaps or crosses
/// unavailable content, the cited page does not match, or the excerpt differs.
pub fn resolve_in_canonical(
    citation: &PassageRef,
    canonical: &CanonicalExtraction,
    actual_source_sha256: &str,
    actual_extraction: ExtractionIdentity,
) -> Result<ResolvedPassage, PassageInvalidDetails> {
    if citation.source_sha256 != actual_source_sha256 {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::SourceChanged,
            message: format!(
                "source digest changed: citation expected `{}`, observed `{actual_source_sha256}`",
                citation.source_sha256
            ),
        });
    }
    if citation.extraction != actual_extraction.id {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::ExtractionMismatch,
            message: format!(
                "extraction rules or version mismatch: citation expected `{}`, actual `{}`",
                citation.extraction, actual_extraction.id
            ),
        });
    }
    if citation.unit != RangeUnit::Utf8Bytes {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::InvalidRange,
            message: "unsupported passage range unit".to_owned(),
        });
    }

    let len = canonical.markdown.len();
    let start = usize::try_from(citation.start).map_err(|_| PassageInvalidDetails {
        reason: PassageRejectionReason::InvalidRange,
        message: "start byte offset overflows platform usize".to_owned(),
    })?;
    let end = usize::try_from(citation.end).map_err(|_| PassageInvalidDetails {
        reason: PassageRejectionReason::InvalidRange,
        message: "end byte offset overflows platform usize".to_owned(),
    })?;

    if start >= end || end > len {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::InvalidRange,
            message: format!(
                "invalid half-open byte range [{start}, {end}) for canonical length {len}"
            ),
        });
    }
    if !canonical.markdown.is_char_boundary(start) || !canonical.markdown.is_char_boundary(end) {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::InvalidRange,
            message: format!(
                "byte range [{start}, {end}) does not lie on UTF-8 character boundaries"
            ),
        });
    }

    if let Some(unavail) = find_overlapping_unavailable(start, end, &canonical.unavailable_ranges) {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::UnavailableContent,
            message: format!(
                "byte range [{start}, {end}) crosses unavailable content ({})",
                unavail.reason
            ),
        });
    }

    let resolved_page = page_for_range(&canonical.page_spans, start, end);
    if let Some(expected_page) = citation.page
        && resolved_page != Some(expected_page)
    {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::InvalidRange,
            message: format!(
                "byte range [{start}, {end}) does not lie within cited page {expected_page}"
            ),
        });
    }

    let slice = &canonical.markdown[start..end];
    if let Some(expected_excerpt) = &citation.excerpt
        && expected_excerpt != slice
    {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::ExcerptMismatch,
            message: "resolved slice does not match citation excerpt".to_owned(),
        });
    }

    let heading_path = heading_path_at(&canonical.markdown, start);

    Ok(ResolvedPassage {
        source_sha256: actual_source_sha256.to_owned(),
        extraction: actual_extraction,
        heading_path,
        page: resolved_page,
        unit: RangeUnit::Utf8Bytes,
        start: citation.start,
        end: citation.end,
        excerpt: slice.to_owned(),
    })
}

/// Returns the 1-based page number if `[start, end)` lies completely within one
/// page span.
fn page_for_range(spans: &[PageByteSpan], start: usize, end: usize) -> Option<u32> {
    spans
        .iter()
        .find(|span| start >= span.start && end <= span.end)
        .map(|span| span.page)
}

fn find_overlapping_unavailable(
    start: usize,
    end: usize,
    ranges: &[UnavailableRange],
) -> Option<&UnavailableRange> {
    ranges.iter().find(|unavail| {
        let u_start = usize::try_from(unavail.start).unwrap_or(usize::MAX);
        let u_end = usize::try_from(unavail.end).unwrap_or(usize::MAX);
        // Reject both direct overlap and crossing a zero-width unavailable page marker.
        let crosses_zero_width = u_start == u_end && start < u_start && end > u_start;
        let overlaps = u_start < u_end && start < u_end && end > u_start;
        crosses_zero_width || overlaps
    })
}

/// Computes the active heading hierarchy at `offset` in canonical `markdown`.
fn heading_path_at(markdown: &str, offset: usize) -> Vec<String> {
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut active_fence: Option<(char, usize)> = None;
    let mut pos = 0usize;

    while pos < markdown.len() && pos < offset {
        let line_end = next_line_end(markdown, pos);
        let line = strip_line_ending(&markdown[pos..line_end]);

        if let Some((fc, fl)) = active_fence {
            if is_closing_fence(line, fc, fl) {
                active_fence = None;
            }
            pos = line_end;
            continue;
        }
        if let Some(fence) = opening_fence(line) {
            active_fence = Some(fence);
            pos = line_end;
            continue;
        }
        if let Some((level, title)) = parse_atx_heading(line) {
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            stack.push((level, title.to_owned()));
        }
        pos = line_end;
    }

    // When `offset` sits at the start of an ATX heading line (a `PassageKind::Heading`
    // passage), include that heading so resolved `heading_path` matches `segment_markdown`.
    if active_fence.is_none() && pos == offset && pos < markdown.len() {
        let line_end = next_line_end(markdown, pos);
        let line = strip_line_ending(&markdown[pos..line_end]);
        if let Some((level, title)) = parse_atx_heading(line) {
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            stack.push((level, title.to_owned()));
        }
    }

    stack.into_iter().map(|(_, title)| title).collect()
}

/// Segments canonical Markdown into logical passage blocks with exact UTF-8
/// byte offsets, enclosing heading hierarchy, and page identity.
pub(crate) fn segment_markdown(markdown: &str, page_spans: &[PageByteSpan]) -> Vec<SegmentedBlock> {
    let mut blocks = Vec::new();
    let mut heading_stack: Vec<(u8, String, String)> = Vec::new();
    let mut pending_heading: Option<(usize, usize)> = None;
    let mut pos = 0usize;
    let len = markdown.len();

    while pos < len {
        // Skip blank lines between blocks.
        let line_end = next_line_end(markdown, pos);
        let line = strip_line_ending(&markdown[pos..line_end]);
        if line.trim().is_empty() {
            pos = line_end;
            continue;
        }

        // ATX heading.
        if let Some((level, title)) = parse_atx_heading(line) {
            // If a previous heading had no body blocks before the next heading,
            // emit it as a heading passage so no text is lost.
            if let Some((h_start, h_end)) = pending_heading.take() {
                blocks.push(SegmentedBlock {
                    kind: PassageKind::Heading,
                    start: h_start,
                    end: h_end,
                    heading_path: heading_stack.iter().map(|(_, t, _)| t.clone()).collect(),
                    heading_lines: heading_stack.iter().map(|(_, _, l)| l.clone()).collect(),
                    page: page_for_range(page_spans, h_start, h_end),
                });
            }
            while heading_stack.last().is_some_and(|(l, _, _)| *l >= level) {
                heading_stack.pop();
            }
            heading_stack.push((level, title.to_owned(), line.to_owned()));
            pending_heading = Some((pos, pos + line.len()));
            pos = line_end;
            continue;
        }

        pending_heading = None;
        let heading_path: Vec<String> = heading_stack.iter().map(|(_, t, _)| t.clone()).collect();
        let heading_lines: Vec<String> = heading_stack.iter().map(|(_, _, l)| l.clone()).collect();

        // Fenced code block: consume atomically through closing fence.
        if let Some((fence_char, fence_len)) = opening_fence(line) {
            let (block_end, next_pos) =
                consume_code_block(markdown, pos, line_end, line.len(), fence_char, fence_len);
            blocks.push(SegmentedBlock {
                kind: PassageKind::CodeBlock,
                start: pos,
                end: block_end,
                heading_path,
                heading_lines,
                page: page_for_range(page_spans, pos, block_end),
            });
            pos = next_pos;
            continue;
        }

        // GFM table: header row + separator row + contiguous pipe rows.
        if is_table_header_at(markdown, pos, line_end) {
            let (block_end, next_pos) = consume_table(markdown, pos, line_end, line.len());
            blocks.push(SegmentedBlock {
                kind: PassageKind::Table,
                start: pos,
                end: block_end,
                heading_path,
                heading_lines,
                page: page_for_range(page_spans, pos, block_end),
            });
            pos = next_pos;
            continue;
        }

        // Blockquote, list, or paragraph: consume until blank line, heading, or fence.
        let kind = if line.trim_start().starts_with('>') {
            PassageKind::Blockquote
        } else if is_list_item(line) {
            PassageKind::List
        } else {
            PassageKind::Paragraph
        };
        let (block_end, next_pos) = consume_text_block(markdown, pos, line_end, line.len());
        blocks.push(SegmentedBlock {
            kind,
            start: pos,
            end: block_end,
            heading_path,
            heading_lines,
            page: page_for_range(page_spans, pos, block_end),
        });
        pos = next_pos;
    }

    if let Some((h_start, h_end)) = pending_heading {
        blocks.push(SegmentedBlock {
            kind: PassageKind::Heading,
            start: h_start,
            end: h_end,
            heading_path: heading_stack.iter().map(|(_, t, _)| t.clone()).collect(),
            heading_lines: heading_stack.iter().map(|(_, _, l)| l.clone()).collect(),
            page: page_for_range(page_spans, h_start, h_end),
        });
    }

    blocks
}

fn consume_code_block(
    markdown: &str,
    pos: usize,
    line_end: usize,
    first_len: usize,
    fence_char: char,
    fence_len: usize,
) -> (usize, usize) {
    let len = markdown.len();
    let mut cursor = line_end;
    let mut block_end = pos + first_len;
    while cursor < len {
        let next_end = next_line_end(markdown, cursor);
        let cur_line = strip_line_ending(&markdown[cursor..next_end]);
        block_end = cursor + cur_line.len();
        cursor = next_end;
        if is_closing_fence(cur_line, fence_char, fence_len) {
            break;
        }
    }
    (block_end, cursor)
}

fn consume_table(markdown: &str, pos: usize, line_end: usize, first_len: usize) -> (usize, usize) {
    let len = markdown.len();
    let mut cursor = line_end;
    let mut block_end = pos + first_len;
    while cursor < len {
        let next_end = next_line_end(markdown, cursor);
        let cur_line = strip_line_ending(&markdown[cursor..next_end]);
        if cur_line.trim().is_empty() || !cur_line.trim_start().starts_with('|') {
            break;
        }
        block_end = cursor + cur_line.len();
        cursor = next_end;
    }
    (block_end, cursor)
}

fn consume_text_block(
    markdown: &str,
    pos: usize,
    line_end: usize,
    first_len: usize,
) -> (usize, usize) {
    let len = markdown.len();
    let mut cursor = line_end;
    let mut block_end = pos + first_len;
    while cursor < len {
        let next_end = next_line_end(markdown, cursor);
        let cur_line = strip_line_ending(&markdown[cursor..next_end]);
        if cur_line.trim().is_empty()
            || parse_atx_heading(cur_line).is_some()
            || opening_fence(cur_line).is_some()
            || is_table_header_at(markdown, cursor, next_end)
        {
            break;
        }
        block_end = cursor + cur_line.len();
        cursor = next_end;
    }
    (block_end, cursor)
}

pub(crate) fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn next_line_end(text: &str, pos: usize) -> usize {
    match text[pos..].find('\n') {
        Some(rel) => pos + rel + 1,
        None => text.len(),
    }
}

/// Parses a `CommonMark` §4.2 ATX heading (0..=3 leading spaces, 1..=6 `#`,
/// space/tab/EOL, optional closing `#` sequence preceded by space/tab).
fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let line = strip_line_ending(line);
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let trimmed = &line[spaces..];
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let content = rest.trim_matches([' ', '\t']);
    let without_hashes = content.trim_end_matches('#');
    let title = if without_hashes.len() < content.len()
        && (without_hashes.is_empty()
            || without_hashes.ends_with(' ')
            || without_hashes.ends_with('\t'))
    {
        without_hashes.trim_end_matches([' ', '\t'])
    } else {
        content
    };
    u8::try_from(hashes).ok().map(|level| (level, title))
}

/// Parses an opening fenced code block line (0..=3 leading spaces, 3+ `` ` `` or
/// `~`, no backticks in info string for backtick fences).
pub(crate) fn opening_fence(line: &str) -> Option<(char, usize)> {
    let line = strip_line_ending(line);
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    let trimmed = &line[spaces..];
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

/// Whether `line` closes an active fenced code block of `(fence_char, fence_len)`.
pub(crate) fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let line = strip_line_ending(line);
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    let trimmed = &line[spaces..];
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= fence_len && trimmed[count..].chars().all(|c| c == ' ' || c == '\t')
}

fn is_table_header_at(markdown: &str, pos: usize, line_end: usize) -> bool {
    let header = strip_line_ending(&markdown[pos..line_end]).trim();
    if !header.starts_with('|') || !header.ends_with('|') || line_end >= markdown.len() {
        return false;
    }
    let sep_end = next_line_end(markdown, line_end);
    let sep = strip_line_ending(&markdown[line_end..sep_end]).trim();
    sep.starts_with('|')
        && sep.ends_with('|')
        && sep.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' '))
        && sep.contains("---")
}

fn is_list_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && trimmed[digits..].starts_with(". ")
}
