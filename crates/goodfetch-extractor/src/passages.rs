//! Passage extraction, citations, and resolution (spec #4757, ticket #4864):
//! computes source SHA-256, versioned extraction identity, heading hierarchies,
//! half-open UTF-8 byte ranges, multi-page and unavailable-content spans, and
//! deterministic citation verification strictly before link numbering, ranking,
//! or added context.
//!
//! Only runs when explicitly requested: plain Markdown output performs zero
//! hashing, segmentation, link numbering, or tokenizer work.

pub mod links;
mod markers;
pub mod selection;

use goodfetch_protocol::page::{
    ExtractionIdentity, MainContentSource, MarkdownContent, Passage, PassageInvalidDetails,
    PassageKind, PassageRef, PassageRejectionReason, PassageSelection, Passages, RangeUnit,
    ResolvedPassage, UnavailableRange,
};
use sha2::{Digest as _, Sha256};

pub(crate) use self::markers::{
    DetachedMarkers, DomMarkerMap, NodeMeta, TextSplit, UnavailableMark,
    append_unlocalized_unavailable, collect_and_redact_dom_markers, has_marker_attr_hint,
    has_unavailable_attr_hint, insert_unavailable_sentinels, prepare_detached_markers,
    redact_unavailable_nodes, strip_injected_sentinels,
};
use crate::extractor::ExtractorIdentity;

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

/// Builds the canonical [`ExtractionIdentity`] for a non-HTML file reader
/// (such as Goodfetch's offline PDF reader, `#4865`) that extracts full
/// paginated Markdown without HTML readability or cosmetic Clean-up rules.
#[must_use]
pub fn reader_extraction_identity(name: &'static str, version: &'static str) -> ExtractionIdentity {
    extraction_identity(
        ExtractorIdentity::borrowed(name, version, "none"),
        MarkdownContent::Full,
        None,
        MainContentSource::Full,
    )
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
    CanonicalExtraction {
        markdown: out,
        page_spans,
        unavailable_ranges,
    }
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
    let blocks = segment_markdown(
        &canonical.markdown,
        &canonical.page_spans,
        &canonical.unavailable_ranges,
    );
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

    let (start, end) = validate_citation_range(citation, canonical)?;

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

    let heading_path = heading_path_at(
        &canonical.markdown,
        start,
        &canonical.page_spans,
        &canonical.unavailable_ranges,
    );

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

fn validate_citation_range(
    citation: &PassageRef,
    canonical: &CanonicalExtraction,
) -> Result<(usize, usize), PassageInvalidDetails> {
    if citation.unit != RangeUnit::Utf8Bytes {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::InvalidRange,
            message: "unsupported passage range unit".to_owned(),
        });
    }

    if let Some(expected_page) = citation.page
        && !canonical
            .page_spans
            .iter()
            .any(|span| span.page == expected_page)
        && let Some(unavail) = canonical
            .unavailable_ranges
            .iter()
            .find(|unavail| unavail.page == Some(expected_page))
    {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::UnavailableContent,
            message: format!(
                "cited page {expected_page} has unavailable content ({})",
                unavail.reason
            ),
        });
    }

    let len = canonical.markdown.len();
    if len == 0
        && let Some(unavail) = canonical.unavailable_ranges.first()
    {
        return Err(PassageInvalidDetails {
            reason: PassageRejectionReason::UnavailableContent,
            message: format!("document has only unavailable content ({})", unavail.reason),
        });
    }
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

    Ok((start, end))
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

fn overlaps_non_empty_unavailable(start: usize, end: usize, ranges: &[UnavailableRange]) -> bool {
    ranges.iter().any(|unavail| {
        let u_start = usize::try_from(unavail.start).unwrap_or(usize::MAX);
        let u_end = usize::try_from(unavail.end).unwrap_or(usize::MAX);
        u_start < u_end && start < u_end && end > u_start
    })
}

/// Whether appending the next line ending at `cur_end` to a block currently
/// ending at `block_end` would cross a zero-width unavailable boundary or
/// overlap a non-empty unavailable range.
fn breaks_for_unavailable(block_end: usize, cur_end: usize, ranges: &[UnavailableRange]) -> bool {
    ranges.iter().any(|unavail| {
        let u_start = usize::try_from(unavail.start).unwrap_or(usize::MAX);
        let u_end = usize::try_from(unavail.end).unwrap_or(usize::MAX);
        if u_start == u_end {
            u_start >= block_end && u_start < cur_end
        } else {
            block_end < u_end && cur_end > u_start
        }
    })
}

/// Whether appending the line `[cur_start, cur_end)` to a block spanning
/// `[block_start, block_end)` crosses a page-span boundary.
fn breaks_for_page(
    block_start: usize,
    block_end: usize,
    cur_start: usize,
    cur_end: usize,
    page_spans: &[PageByteSpan],
) -> bool {
    if page_spans.is_empty() {
        return false;
    }
    let prev_page = page_for_range(page_spans, block_start, block_end);
    let next_page = page_for_range(page_spans, cur_start, cur_end);
    prev_page != next_page
        || (prev_page.is_some() && page_for_range(page_spans, block_start, cur_end) != prev_page)
}

/// Whether `line` consists only of blockquote `>` markers and spaces/tabs
/// (e.g. a bare `> ` separator line inside a multi-paragraph blockquote).
pub(crate) fn is_bare_blockquote_line(line: &str) -> bool {
    let mut saw_gt = false;
    for byte in line.bytes() {
        match byte {
            b'>' => saw_gt = true,
            b' ' | b'\t' => {}
            _ => return false,
        }
    }
    saw_gt
}
/// Computes the active heading hierarchy at `offset` in canonical `markdown`,
/// ignoring lines covered by non-empty unavailable ranges and terminating
/// unclosed code fences at page or unavailable boundaries.
fn heading_path_at(
    markdown: &str,
    offset: usize,
    page_spans: &[PageByteSpan],
    unavailable_ranges: &[UnavailableRange],
) -> Vec<String> {
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut active_fence: Option<(Fence, Option<u32>, usize)> = None;
    let mut pos = 0usize;

    while pos < markdown.len() && pos < offset {
        let line_end = next_line_end(markdown, pos);
        let line = strip_line_ending(&markdown[pos..line_end]);
        let line_content_end = pos + line.len();
        if overlaps_non_empty_unavailable(pos, line_content_end, unavailable_ranges) {
            active_fence = None;
            pos = line_end;
            continue;
        }

        if let Some((fence, fence_page, fence_end)) = active_fence {
            let cur_page = page_for_range(page_spans, pos, line_content_end);
            if (!page_spans.is_empty() && cur_page != fence_page)
                || breaks_for_unavailable(fence_end, line_content_end, unavailable_ranges)
            {
                active_fence = None;
            } else {
                active_fence = if fence.closes_line(line) {
                    None
                } else {
                    Some((fence, fence_page, line_content_end))
                };
                pos = line_end;
                continue;
            }
        }
        if let Some(fence) = Fence::opening(line) {
            let fence_page = page_for_range(page_spans, pos, line_content_end);
            active_fence = Some((fence, fence_page, line_content_end));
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

    if let Some((_, fence_page, fence_end)) = active_fence
        && ((!page_spans.is_empty() && page_for_range(page_spans, offset, offset) != fence_page)
            || breaks_for_unavailable(fence_end, offset, unavailable_ranges))
    {
        active_fence = None;
    }

    // When `offset` sits at the start of an ATX heading line (a `PassageKind::Heading`
    // passage), include that heading so resolved `heading_path` matches `segment_markdown`.
    if active_fence.is_none() && pos == offset && pos < markdown.len() {
        let line_end = next_line_end(markdown, pos);
        let line = strip_line_ending(&markdown[pos..line_end]);
        if !overlaps_non_empty_unavailable(pos, pos + line.len(), unavailable_ranges)
            && let Some((level, title)) = parse_atx_heading(line)
        {
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            stack.push((level, title.to_owned()));
        }
    }

    stack.into_iter().map(|(_, title)| title).collect()
}

fn push_heading_block(
    blocks: &mut Vec<SegmentedBlock>,
    heading_stack: &[(u8, String, String)],
    page_spans: &[PageByteSpan],
    h_start: usize,
    h_end: usize,
) {
    blocks.push(SegmentedBlock {
        kind: PassageKind::Heading,
        start: h_start,
        end: h_end,
        heading_path: heading_stack.iter().map(|(_, t, _)| t.clone()).collect(),
        heading_lines: heading_stack.iter().map(|(_, _, l)| l.clone()).collect(),
        page: page_for_range(page_spans, h_start, h_end),
    });
}

/// Segments canonical Markdown into logical passage blocks with exact UTF-8
/// byte offsets, enclosing heading hierarchy, and page identity, skipping any
/// lines covered by non-empty unavailable ranges.
pub(crate) fn segment_markdown(
    markdown: &str,
    page_spans: &[PageByteSpan],
    unavailable_ranges: &[UnavailableRange],
) -> Vec<SegmentedBlock> {
    let mut blocks = Vec::new();
    let mut heading_stack: Vec<(u8, String, String)> = Vec::new();
    let mut pending_heading: Option<(usize, usize)> = None;
    let mut pos = 0usize;
    let len = markdown.len();
    let scanner = BlockScanner {
        markdown,
        page_spans,
        unavailable_ranges,
    };

    while pos < len {
        // Skip blank lines and leading bare blockquote separators between blocks.
        let line_end = next_line_end(markdown, pos);
        let line = strip_line_ending(&markdown[pos..line_end]);
        if line.trim().is_empty()
            || is_bare_blockquote_line(line)
            || overlaps_non_empty_unavailable(pos, pos + line.len(), unavailable_ranges)
        {
            pos = line_end;
            continue;
        }

        // ATX heading.
        if let Some((level, title)) = parse_atx_heading(line) {
            // If a previous heading had no body blocks before the next heading,
            // emit it as a heading passage so no text is lost.
            if let Some((h_start, h_end)) = pending_heading.take() {
                push_heading_block(&mut blocks, &heading_stack, page_spans, h_start, h_end);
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

        // Fenced code block: consume atomically through closing fence, stopping
        // before crossing a page-span or unavailable-content boundary.
        if let Some(fence) = Fence::opening(line) {
            let (block_end, next_pos) =
                scanner.consume_code_block(pos, line_end, line.len(), fence);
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
            let (block_end, next_pos) =
                scanner.consume_lines_while(pos, line_end, line.len(), |cur_line, _, _| {
                    cur_line.trim_start().starts_with('|')
                });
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
        let (block_end, next_pos) =
            scanner.consume_lines_while(pos, line_end, line.len(), |cur_line, cursor, next_end| {
                parse_atx_heading(cur_line).is_none()
                    && Fence::opening(cur_line).is_none()
                    && !is_table_header_at(markdown, cursor, next_end)
            });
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
        push_heading_block(&mut blocks, &heading_stack, page_spans, h_start, h_end);
    }

    blocks
}

struct BlockScanner<'a> {
    markdown: &'a str,
    page_spans: &'a [PageByteSpan],
    unavailable_ranges: &'a [UnavailableRange],
}

impl BlockScanner<'_> {
    fn consume_code_block(
        &self,
        pos: usize,
        line_end: usize,
        first_len: usize,
        fence: Fence,
    ) -> (usize, usize) {
        let len = self.markdown.len();
        let mut cursor = line_end;
        let mut block_end = pos + first_len;
        while cursor < len {
            let next_end = next_line_end(self.markdown, cursor);
            let cur_line = strip_line_ending(&self.markdown[cursor..next_end]);
            let cur_end = cursor + cur_line.len();
            if breaks_for_unavailable(block_end, cur_end, self.unavailable_ranges)
                || breaks_for_page(pos, block_end, cursor, cur_end, self.page_spans)
            {
                break;
            }
            block_end = cur_end;
            cursor = next_end;
            if fence.closes_line(cur_line) {
                break;
            }
        }
        (block_end, cursor)
    }

    fn consume_lines_while(
        &self,
        pos: usize,
        line_end: usize,
        first_len: usize,
        mut should_continue: impl FnMut(&str, usize, usize) -> bool,
    ) -> (usize, usize) {
        let len = self.markdown.len();
        let mut cursor = line_end;
        let mut block_end = pos + first_len;
        while cursor < len {
            let next_end = next_line_end(self.markdown, cursor);
            let cur_line = strip_line_ending(&self.markdown[cursor..next_end]);
            let cur_end = cursor + cur_line.len();
            if cur_line.trim().is_empty()
                || breaks_for_unavailable(block_end, cur_end, self.unavailable_ranges)
                || breaks_for_page(pos, block_end, cursor, cur_end, self.page_spans)
                || !should_continue(cur_line, cursor, next_end)
            {
                break;
            }
            block_end = cur_end;
            cursor = next_end;
        }
        (block_end, cursor)
    }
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
pub(crate) fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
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

/// Outside list and blockquote containers, a fence may be indented by at most
/// three spaces. Link numbering removes its container prefixes separately.
fn plain_fence_content(line: &str) -> &str {
    let line = strip_line_ending(line);
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    &line[spaces..]
}

#[derive(Clone, Copy)]
struct Fence {
    marker: char,
    length: usize,
}

impl Fence {
    fn opening(line: &str) -> Option<Self> {
        Self::parse(plain_fence_content(line))
    }

    fn closes_line(self, line: &str) -> bool {
        self.closes(plain_fence_content(line))
    }

    /// A backtick fence cannot have a backtick in its info string.
    fn parse(content: &str) -> Option<Self> {
        let marker = content.chars().next()?;
        if !matches!(marker, '`' | '~') {
            return None;
        }
        let length = content.chars().take_while(|&c| c == marker).count();
        if length < 3 || (marker == '`' && content[length..].contains('`')) {
            return None;
        }
        Some(Self { marker, length })
    }

    fn closes(self, content: &str) -> bool {
        let count = content.chars().take_while(|&c| c == self.marker).count();
        count >= self.length && content[count..].chars().all(|c| matches!(c, ' ' | '\t'))
    }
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
