//! Unit tests for PDF passage provenance, resolution, selection, and
//! counted-work budgets (spec #4757, ticket #4865).

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{ConvertUnsupportedReason, DocumentTextStatus};
use goodfetch_protocol::page::passages::{
    MainContentSource, PassageKind, PassageRankMode, PassageRef, PassageRejectionReason,
    PassageSelection, RangeUnit, TokenCountMode,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, HtmlKind, MarkdownContent, MarkdownFormat, MarkdownOptions,
};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};

use super::passages::{PDF_EXTRACTOR_NAME, PDF_EXTRACTOR_VERSION, pdf_extraction_identity};
use super::{PDF_CONTENT_TYPE, parse_pdf_document};
use crate::convert::{DocumentParseOptions, ParsedDocument, parse_document};
use crate::convert_error::ConvertError;
use crate::passages::source_sha256;
use goodfetch_protocol::page::PageFormats;
use goodfetch_protocol::page::passages::ResolvedPassage;

fn parse_pdf(bytes: &[u8], work: &CountedWork) -> ParsedDocument {
    parse_document(
        bytes,
        PDF_CONTENT_TYPE,
        &DocumentParseOptions::default(),
        work,
    )
    .expect("parse PDF via ParsedDocument")
}

fn pdf_page_formats(
    parsed: &ParsedDocument,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    parsed.page_formats_with_options(None, request, None, None, url)
}

fn pdf_page_formats_with_options(
    parsed: &ParsedDocument,
    raw_bytes: Option<&[u8]>,
    request: &FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    parsed.page_formats_with_options(raw_bytes, request, resolve, selection, url)
}

fn resolve_pdf_passage(
    parsed: &ParsedDocument,
    raw_bytes: Option<&[u8]>,
    citation: &PassageRef,
) -> Result<ResolvedPassage, ConvertError> {
    parsed
        .page_formats_with_options(
            raw_bytes,
            &FormatsRequest::default(),
            Some(citation),
            None,
            "https://example.test/doc.pdf",
        )
        .map(|formats| {
            formats
                .resolved
                .expect("resolve request must populate resolved passage")
        })
}

#[derive(Clone)]
enum PageSpec<'a> {
    Text(&'a str),
    Scanned,
    Blank,
    CorruptStream,
}

fn build_pdf(pages: &[PageSpec<'_>], title: Option<&str>, author: Option<&str>) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();

    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });

    let image_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 2,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8,
        },
        vec![0xFF, 0x00, 0x00, 0xFF],
    ));

    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
        "XObject" => dictionary! { "Im1" => image_id },
    });

    let mut kids = Vec::with_capacity(pages.len());
    for spec in pages {
        let mut page_dict = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => resources_id,
        };
        match spec {
            PageSpec::Text(ops) => {
                let stream_id =
                    doc.add_object(Stream::new(Dictionary::new(), ops.as_bytes().to_vec()));
                page_dict.set("Contents", stream_id);
            }
            PageSpec::Scanned => {
                let stream_id = doc.add_object(Stream::new(
                    Dictionary::new(),
                    b"q 200 0 0 200 72 500 cm /Im1 Do Q".to_vec(),
                ));
                page_dict.set("Contents", stream_id);
            }
            PageSpec::Blank => {}
            PageSpec::CorruptStream => {
                let stream_id = doc.add_object(Stream::new(
                    dictionary! { "Filter" => "FlateDecode" },
                    vec![0x78, 0x9C, 0xFF, 0xFE, 0x00, 0x01, 0x02],
                ));
                page_dict.set("Contents", stream_id);
            }
        }
        let leaf_id = doc.add_object(page_dict);
        kids.push(Object::Reference(leaf_id));
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => i64::try_from(pages.len()).unwrap_or(0),
        }),
    );

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    if title.is_some() || author.is_some() {
        let mut info = Dictionary::new();
        if let Some(title) = title {
            info.set("Title", Object::string_literal(title));
        }
        if let Some(author) = author {
            info.set("Author", Object::string_literal(author));
        }
        let info_id = doc.add_object(info);
        doc.trailer.set("Info", info_id);
    }

    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("save synthetic PDF");
    bytes
}

/// Seven-page PDF with identical accented (`résumé`, `WinAnsi` `\351`) passages on
/// pages 2 and 7 around an unavailable page 3 (`Scanned` or `CorruptStream`)
/// and blank middle pages 4..=6.
fn seven_page_repeated_pdf(page3: PageSpec<'static>, title: Option<&str>) -> Vec<u8> {
    let page1 = concat!(
        "BT /F1 20 Tf 72 720 Td (Quarterly Report) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Opening executive summary.) Tj ET\n",
    );
    // WinAnsi 0xE9 = octal \351 = UTF-8 `é` (2 bytes: 0xC3 0xA9).
    let repeated = concat!(
        "BT /F1 16 Tf 72 720 Td (Findings) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Repeated r\\351sum\\351 observation holds steady.) Tj ET\n",
    );
    build_pdf(
        &[
            PageSpec::Text(page1),
            PageSpec::Text(repeated),
            page3,
            PageSpec::Blank,
            PageSpec::Blank,
            PageSpec::Blank,
            PageSpec::Text(repeated),
        ],
        title,
        Some("Audit Team"),
    )
}

#[test]
fn pdf_passages_resolve_page_2_and_page_7_separately_across_unavailable_page_3() {
    assert_repeated_pdf_passages("scanned", PageSpec::Scanned, "scanned_no_selectable_text");
    assert_repeated_pdf_passages("unreadable", PageSpec::CorruptStream, "unreadable_page");
}

fn assert_repeated_pdf_passages(label: &str, page3: PageSpec<'static>, expected_reason: &str) {
    let pdf_bytes = seven_page_repeated_pdf(page3, Some("Audit v1"));
    let work = CountedWork::default();
    let parsed = parse_pdf(&pdf_bytes, &work);

    let res = pdf_page_formats_with_options(
        &parsed,
        Some(&pdf_bytes),
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/report.pdf",
    )
    .expect("extract PDF passages");

    let passages = res.passages.as_ref().expect("passages populated");
    assert_eq!(passages.source_sha256, source_sha256(&pdf_bytes));
    assert_eq!(passages.extraction, pdf_extraction_identity());
    assert_eq!(passages.extraction.extractor, PDF_EXTRACTOR_NAME);
    assert_eq!(passages.extraction.extractor_version, PDF_EXTRACTOR_VERSION);
    assert_eq!(passages.extraction.content, MarkdownContent::Full);
    assert_eq!(
        passages.extraction.main_content_source,
        MainContentSource::Full
    );

    // Unavailable page 3 is recorded and never shifts page 7's numbering.
    assert_eq!(passages.unavailable_ranges.len(), 1, "{label}");
    assert_eq!(passages.unavailable_ranges[0].page, Some(3), "{label}");
    assert_eq!(
        passages.unavailable_ranges[0].reason, expected_reason,
        "{label}"
    );

    let repeated: Vec<_> = passages
        .passages
        .iter()
        .filter(|p| p.excerpt == "Repeated résumé observation holds steady.")
        .collect();
    assert_eq!(
        repeated.len(),
        2,
        "{label}: expected two copies: {:#?}",
        passages.passages
    );
    assert_eq!(repeated[0].page, Some(2), "{label}");
    assert_eq!(repeated[0].citation.page, Some(2), "{label}");
    assert_eq!(repeated[1].page, Some(7), "{label}");
    assert_eq!(repeated[1].citation.page, Some(7), "{label}");
    assert_ne!(
        repeated[0].citation.start, repeated[1].citation.start,
        "{label}: copies must occupy distinct byte ranges"
    );
    assert_eq!(
        repeated[0].heading_path,
        vec!["Quarterly Report", "Findings"]
    );
    assert_eq!(
        repeated[1].heading_path,
        vec!["Quarterly Report", "Findings"]
    );

    // Canonical byte ranges slice the returned Markdown directly.
    let md = res.markdown.as_deref().expect("markdown present");
    for copy in &repeated {
        let s = usize::try_from(copy.citation.start).unwrap();
        let e = usize::try_from(copy.citation.end).unwrap();
        assert_eq!(&md[s..e], copy.excerpt, "{label}");
    }

    // Resolve page 2 and page 7 independently.
    let resolved_p2 = resolve_pdf_passage(&parsed, Some(&pdf_bytes), &repeated[0].citation)
        .expect("page 2 resolves");
    let resolved_p7 = resolve_pdf_passage(&parsed, Some(&pdf_bytes), &repeated[1].citation)
        .expect("page 7 resolves");
    assert_eq!(resolved_p2.page, Some(2), "{label}");
    assert_eq!(resolved_p7.page, Some(7), "{label}");
    assert_eq!(resolved_p2.start, repeated[0].citation.start);
    assert_eq!(resolved_p7.start, repeated[1].citation.start);
    assert_eq!(
        resolved_p2.excerpt,
        "Repeated résumé observation holds steady."
    );
    assert_eq!(
        resolved_p7.excerpt,
        "Repeated résumé observation holds steady."
    );
    assert_eq!(
        resolved_p7.heading_path,
        vec!["Quarterly Report", "Findings"]
    );

    // Swapping cited page numbers must fail with InvalidRange.
    let mut wrong_page = repeated[1].citation.clone();
    wrong_page.page = Some(2);
    let err = resolve_pdf_passage(&parsed, Some(&pdf_bytes), &wrong_page)
        .expect_err("page 7 bytes cited as page 2 must fail");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::InvalidRange
        ),
        "{label}: got {err:?}"
    );

    // Spanning across unavailable page 3 must fail with UnavailableContent.
    let crossing = PassageRef {
        source_sha256: passages.source_sha256.clone(),
        extraction: passages.extraction.id.clone(),
        start: repeated[0].citation.start,
        end: repeated[1].citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err = resolve_pdf_passage(&parsed, Some(&pdf_bytes), &crossing)
        .expect_err("range crossing unavailable page 3 must fail");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::UnavailableContent
        ),
        "{label}: got {err:?}"
    );

    // Cutting through the two UTF-8 bytes of `é` must fail with InvalidRange.
    let accent_rel = repeated[1].excerpt.find('é').expect("accented é present");
    let mid_accent = repeated[1].citation.start + u64::try_from(accent_rel + 1).unwrap();
    let bisected = PassageRef {
        source_sha256: passages.source_sha256.clone(),
        extraction: passages.extraction.id.clone(),
        start: mid_accent,
        end: repeated[1].citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: Some(7),
        excerpt: None,
    };
    let err = resolve_pdf_passage(&parsed, Some(&pdf_bytes), &bisected)
        .expect_err("bisecting UTF-8 character é must fail");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::InvalidRange
        ),
        "{label}: got {err:?}"
    );

    // All repeated projections and resolutions reuse the single parse.
    assert_eq!(work.read(Row::PageDocumentParses), 1, "{label}");
    assert_eq!(work.read(Row::PageParses), 0, "{label}");
}

#[test]
fn pdf_passage_resolution_rejects_changed_source_mismatched_extraction_excerpt_and_missing_bytes() {
    let v1_bytes = seven_page_repeated_pdf(PageSpec::Scanned, Some("Audit v1"));
    // Identical extracted text on every page, but different `/Info` Title -> different source bytes.
    let v2_bytes = seven_page_repeated_pdf(PageSpec::Scanned, Some("Audit v2"));
    assert_ne!(source_sha256(&v1_bytes), source_sha256(&v2_bytes));

    let work = CountedWork::default();
    let parsed_v1 = parse_pdf(&v1_bytes, &work);
    let parsed_v2 = parse_pdf(&v2_bytes, &work);

    let p1 = pdf_page_formats_with_options(
        &parsed_v1,
        Some(&v1_bytes),
        &FormatsRequest {
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/report.pdf",
    )
    .expect("passages v1")
    .passages
    .expect("passages present");
    let cite_p7 = p1
        .passages
        .iter()
        .find(|p| p.page == Some(7))
        .expect("page 7 citation")
        .citation
        .clone();

    // 1. Changed source with identical text must fail with SourceChanged.
    let err = resolve_pdf_passage(&parsed_v2, Some(&v2_bytes), &cite_p7)
        .expect_err("changed PDF bytes must invalidate citation");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::SourceChanged
        ),
        "got {err:?}"
    );

    // 2. Changed extraction rules/extractor must fail with ExtractionMismatch.
    let mut wrong_extractor = cite_p7.clone();
    wrong_extractor.extraction = "dom_smoothie@1|main|retry|rules:1|clean:none".to_owned();
    let err = resolve_pdf_passage(&parsed_v1, Some(&v1_bytes), &wrong_extractor)
        .expect_err("HTML extractor id must not resolve against PDF");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::ExtractionMismatch
        ),
        "got {err:?}"
    );

    // 3. Mismatched excerpt must fail with ExcerptMismatch.
    let mut wrong_excerpt = cite_p7.clone();
    wrong_excerpt.excerpt = Some("Different text".to_owned());
    let err = resolve_pdf_passage(&parsed_v1, Some(&v1_bytes), &wrong_excerpt)
        .expect_err("excerpt mismatch must fail");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::ExcerptMismatch
        ),
        "got {err:?}"
    );

    // 4. Missing source evidence (`raw_bytes = None`) must fail closed without fetching.
    let err = resolve_pdf_passage(&parsed_v1, None, &cite_p7)
        .expect_err("missing source evidence must reject resolution");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::UnavailableContent
        ),
        "got {err:?}"
    );
    let err = pdf_page_formats_with_options(
        &parsed_v1,
        None,
        &FormatsRequest {
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/report.pdf",
    )
    .expect_err("missing source evidence must reject passage extraction");
    assert!(
        matches!(
            err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::UnavailableContent
        ),
        "got {err:?}"
    );

    // 5. Plain output succeeds with `raw_bytes = None` (zero fingerprint on plain output).
    let plain = pdf_page_formats(
        &parsed_v1,
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            per_page_markdown: Some(Asked),
            layout: Some(Asked),
            metadata: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/report.pdf",
    )
    .expect("plain output requires no source bytes or fingerprint");
    assert!(plain.passages.is_none());
    assert!(plain.resolved.is_none());
    assert!(plain.markdown.is_some());
    assert!(plain.text.is_some());
}

#[test]
fn pdf_selection_ranking_budgeting_and_numbered_links_preserve_canonical_citations() {
    let page1 = concat!(
        "BT /F1 20 Tf 72 720 Td (Guide) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (See [Docs]\\(https://example.test/a\\) for budget notes.) Tj ET\n",
    );
    let page2 = concat!(
        "BT /F1 16 Tf 72 720 Td (Alpha) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Repeated budget note with r\\351sum\\351 details.) Tj ET\n",
    );
    let page7 = concat!(
        "BT /F1 16 Tf 72 720 Td (Beta) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Repeated budget note with r\\351sum\\351 details.) Tj ET\n",
    );
    let pdf_bytes = build_pdf(
        &[
            PageSpec::Text(page1),
            PageSpec::Text(page2),
            PageSpec::Scanned,
            PageSpec::Blank,
            PageSpec::Blank,
            PageSpec::Blank,
            PageSpec::Text(page7),
        ],
        None,
        None,
    );
    let work = CountedWork::default();
    let parsed = parse_pdf(&pdf_bytes, &work);

    // Ranking + estimate budget + numbered_links on markdown.
    let ranked = pdf_page_formats_with_options(
        &parsed,
        Some(&pdf_bytes),
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                content: MarkdownContent::Full,
                numbered_links: true,
            })),
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        Some(&PassageSelection {
            query: Some("budget résumé".to_owned()),
            rank: Some(PassageRankMode::Keyword),
            max_tokens: Some(40),
            token_count: Some(TokenCountMode::Estimate),
            numbered_links: true,
        }),
        "https://example.test/guide.pdf",
    )
    .expect("ranked PDF passages");

    let numbered_md = ranked.markdown.as_deref().expect("numbered markdown");
    assert!(
        numbered_md.contains("[1]: https://example.test/a"),
        "expected numbered link reference list: {numbered_md}"
    );
    let passages = ranked.passages.as_ref().expect("passages present");
    let budget = passages.budget.as_ref().expect("budget present");
    assert_eq!(budget.max_tokens, 40);
    assert_eq!(budget.used.mode, TokenCountMode::Estimate);
    assert!(budget.used.tokens <= 40);
    assert_ne!(passages.chunks, []);

    // Deterministic tie-breaking: page 2 appears before page 7 when scores match.
    let tied: Vec<_> = passages
        .passages
        .iter()
        .filter(|p| p.excerpt == "Repeated budget note with résumé details.")
        .collect();
    assert_eq!(tied.len(), 2);
    assert_eq!(tied[0].score, tied[1].score);
    assert_eq!(tied[0].page, Some(2));
    assert_eq!(tied[1].page, Some(7));

    // Even with `numbered_links: true`, every chunk citation resolves against canonical PDF bytes.
    for chunk in &passages.chunks {
        for cite in &chunk.citations {
            resolve_pdf_passage(&parsed, Some(&pdf_bytes), cite)
                .expect("chunk citation must resolve against canonical PDF");
        }
    }

    // Oversized unit reporting when max_tokens is too small to fit even one unit.
    let tiny = pdf_page_formats_with_options(
        &parsed,
        Some(&pdf_bytes),
        &FormatsRequest::default(),
        None,
        Some(&PassageSelection {
            query: None,
            rank: None,
            max_tokens: Some(1),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: false,
        }),
        "https://example.test/guide.pdf",
    )
    .expect("oversized budget report");
    let tiny_budget = tiny
        .passages
        .as_ref()
        .and_then(|p| p.budget.as_ref())
        .expect("budget report");
    assert_eq!(tiny_budget.used.mode, TokenCountMode::Exact);
    assert!(
        !tiny_budget.oversized_units.is_empty(),
        "expected oversized_units for max_tokens=1"
    );

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
}

#[test]
fn pdf_heading_only_cover_page_and_scanned_only_pdf_and_incompatible_formats() {
    // 1. Heading-only cover page 1 + unavailable page 2 + chapter heading + body on page 3 preserves cover page 1 heading.
    let cover_pdf = build_pdf(
        &[
            PageSpec::Text("BT /F1 20 Tf 72 720 Td (Cover Title) Tj ET\n"),
            PageSpec::Scanned,
            PageSpec::Text(concat!(
                "BT /F1 16 Tf 72 720 Td (Chapter Three) Tj ET\n",
                "BT /F1 12 Tf 72 680 Td (Page three paragraph.) Tj ET\n",
            )),
        ],
        None,
        None,
    );
    let work = CountedWork::default();
    let parsed_cover = parse_pdf(&cover_pdf, &work);
    let cover_res = pdf_page_formats_with_options(
        &parsed_cover,
        Some(&cover_pdf),
        &FormatsRequest {
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/cover.pdf",
    )
    .expect("cover passages");
    let cover_passages = cover_res.passages.as_ref().expect("passages");
    assert!(
        cover_passages
            .passages
            .iter()
            .any(|p| p.kind == PassageKind::Heading && p.page == Some(1)),
        "cover page heading must not be dropped across unavailable page 2: {:#?}",
        cover_passages.passages
    );
    let p3 = cover_passages
        .passages
        .iter()
        .find(|p| p.page == Some(3))
        .expect("page 3 body passage");
    assert_eq!(p3.heading_path, vec!["Cover Title", "Chapter Three"]);
    let resolved_p3 = resolve_pdf_passage(&parsed_cover, Some(&cover_pdf), &p3.citation)
        .expect("page 3 resolves");
    assert_eq!(
        resolved_p3.heading_path,
        vec!["Cover Title", "Chapter Three"]
    );

    // 2. Scanned-only PDF yields InsufficientText, empty passages, and explicit unavailable ranges.
    let scanned_pdf = build_pdf(&[PageSpec::Scanned, PageSpec::Blank], None, None);
    let parsed_scanned = parse_pdf(&scanned_pdf, &work);
    let scanned_res = pdf_page_formats_with_options(
        &parsed_scanned,
        Some(&scanned_pdf),
        &FormatsRequest {
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/scan.pdf",
    )
    .expect("scanned passages");
    assert_eq!(
        scanned_res.text_status,
        Some(DocumentTextStatus::InsufficientText)
    );
    let scanned_passages = scanned_res.passages.as_ref().expect("passages");
    assert_eq!(scanned_passages.passages, []);
    assert_eq!(scanned_passages.unavailable_ranges.len(), 1);
    assert_eq!(scanned_passages.unavailable_ranges[0].page, Some(1));

    // 3. Incompatible format combinations with `passages` fail before projection.
    let assert_incompatible = |req: FormatsRequest, expected_reason: ConvertUnsupportedReason| {
        let err = pdf_page_formats_with_options(
            &parsed_cover,
            Some(&cover_pdf),
            &req,
            None,
            None,
            "https://example.test/cover.pdf",
        )
        .expect_err("incompatible PDF format must fail");
        assert!(
            matches!(err, ConvertError::Unsupported { reason, .. } if reason == expected_reason),
            "got {err:?}"
        );
    };
    assert_incompatible(
        FormatsRequest {
            passages: Some(Asked),
            html: Some(HtmlFormat::Options(goodfetch_protocol::page::HtmlOptions {
                kind: HtmlKind::Main,
            })),
            ..FormatsRequest::default()
        },
        ConvertUnsupportedReason::IncompatibleFormats,
    );
    assert_incompatible(
        FormatsRequest {
            passages: Some(Asked),
            ocr: Some(Asked),
            ..FormatsRequest::default()
        },
        ConvertUnsupportedReason::OcrAssetsUnavailable,
    );
    assert_incompatible(
        FormatsRequest {
            passages: Some(Asked),
            links: Some(Asked),
            ..FormatsRequest::default()
        },
        ConvertUnsupportedReason::IncompatibleFormats,
    );
}

#[test]
fn pdf_passages_unavailable_resolve_code_fence_boundaries_and_trailing_newline() {
    let work = CountedWork::default();

    // 1. Scanned-only PDF: resolve with cited unavailable page OR page: None returns UnavailableContent.
    let scanned_pdf = build_pdf(&[PageSpec::Scanned, PageSpec::Blank], None, None);
    let parsed_scanned = parse_pdf(&scanned_pdf, &work);
    let scanned_sha = source_sha256(&scanned_pdf);
    let pdf_id = pdf_extraction_identity().id;
    for page in [Some(1), None] {
        let err = resolve_pdf_passage(
            &parsed_scanned,
            Some(&scanned_pdf),
            &PassageRef {
                source_sha256: scanned_sha.clone(),
                extraction: pdf_id.clone(),
                start: 0,
                end: 10,
                unit: RangeUnit::Utf8Bytes,
                page,
                excerpt: None,
            },
        )
        .expect_err("scanned-only PDF resolve must fail");
        assert!(
            matches!(
                err,
                ConvertError::PassageInvalid(ref d)
                    if d.reason == PassageRejectionReason::UnavailableContent
            ),
            "expected UnavailableContent for scanned-only page={page:?}, got {err:?}"
        );
    }

    // 2. Multi-page PDF with scanned page 3 and unreadable page 4: explicitly citing page 3 or 4 returns UnavailableContent.
    let mixed_pdf = build_pdf(
        &[
            PageSpec::Text("BT /F1 12 Tf 72 720 Td (Page one available text.) Tj ET"),
            PageSpec::Blank,
            PageSpec::Scanned,
            PageSpec::CorruptStream,
            PageSpec::Text("BT /F1 12 Tf 72 720 Td (Page five available text.) Tj ET"),
        ],
        None,
        None,
    );
    let parsed_mixed = parse_pdf(&mixed_pdf, &work);
    let mixed_sha = source_sha256(&mixed_pdf);
    for unavail_page in [3_u32, 4_u32] {
        let err = resolve_pdf_passage(
            &parsed_mixed,
            Some(&mixed_pdf),
            &PassageRef {
                source_sha256: mixed_sha.clone(),
                extraction: pdf_id.clone(),
                start: 0,
                end: 5,
                unit: RangeUnit::Utf8Bytes,
                page: Some(unavail_page),
                excerpt: None,
            },
        )
        .expect_err("explicitly citing unavailable page must fail");
        assert!(
            matches!(
                err,
                ConvertError::PassageInvalid(ref d)
                    if d.reason == PassageRejectionReason::UnavailableContent
            ),
            "expected UnavailableContent for cited page {unavail_page}, got {err:?}"
        );
    }

    // 3. Unclosed Markdown code fence on page 2 followed by Scanned page 3 and headed page 4
    //    must terminate at page 2 without dropping page 2 or page 4, and must reset heading_path_at fence state.
    let fence_unavail_pdf = build_pdf(
        &[
            PageSpec::Text("BT /F1 12 Tf 72 720 Td (Intro page 1.) Tj ET"),
            PageSpec::Text("BT /F1 12 Tf 72 720 Td (```rust) Tj 0 -30 Td (let x = 1;) Tj ET"),
            PageSpec::Scanned,
            PageSpec::Text(
                "BT /F1 20 Tf 72 720 Td (Chapter Four) Tj /F1 12 Tf 0 -40 Td (Page 4 important text.) Tj ET",
            ),
        ],
        None,
        None,
    );
    let parsed_fence = parse_pdf(&fence_unavail_pdf, &work);
    let fence_res = pdf_page_formats_with_options(
        &parsed_fence,
        Some(&fence_unavail_pdf),
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/fence.pdf",
    )
    .expect("fence PDF passages");
    let fence_passages = fence_res.passages.as_ref().expect("passages");
    let p1 = fence_passages
        .passages
        .iter()
        .find(|p| p.page == Some(1))
        .expect("page 1 survives");
    let p2 = fence_passages
        .passages
        .iter()
        .find(|p| p.page == Some(2))
        .expect("page 2 unclosed fence survives");
    let p4 = fence_passages
        .passages
        .iter()
        .find(|p| p.page == Some(4))
        .expect("page 4 after scanned page survives");
    assert_eq!(p1.excerpt, "Intro page 1.");
    assert_eq!(p2.kind, PassageKind::CodeBlock);
    assert!(p2.excerpt.starts_with("```rust"), "{p2:?}");
    assert_eq!(p4.excerpt, "Page 4 important text.");
    assert_eq!(p4.heading_path, vec!["Chapter Four"]);
    let resolved_p4 = resolve_pdf_passage(&parsed_fence, Some(&fence_unavail_pdf), &p4.citation)
        .expect("page 4 resolves");
    assert_eq!(resolved_p4.page, Some(4));
    assert_eq!(resolved_p4.heading_path, vec!["Chapter Four"]);

    // 4. Unclosed fence on page 1 followed directly by page 2 text never merges across pages.
    let adjacent_fence_pdf = build_pdf(
        &[
            PageSpec::Text("BT /F1 12 Tf 72 720 Td (```) Tj ET"),
            PageSpec::Text("BT /F1 12 Tf 72 720 Td (Page 2 normal paragraph.) Tj ET"),
        ],
        None,
        None,
    );
    let parsed_adj = parse_pdf(&adjacent_fence_pdf, &work);
    let adj_res = pdf_page_formats_with_options(
        &parsed_adj,
        Some(&adjacent_fence_pdf),
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        None,
        None,
        "https://example.test/adj-fence.pdf",
    )
    .expect("adjacent fence passages");
    let adj_passages = adj_res.passages.as_ref().expect("passages");
    assert_eq!(adj_passages.passages.len(), 2, "{adj_passages:#?}");
    assert_eq!(adj_passages.passages[0].page, Some(1));
    assert_eq!(adj_passages.passages[0].excerpt, "```");
    assert_eq!(adj_passages.passages[1].page, Some(2));
    assert_eq!(adj_passages.passages[1].excerpt, "Page 2 normal paragraph.");

    // 5. Canonical length matches combined_markdown exactly (no 1-byte trailing newline divergence).
    let adj_md = adj_res.markdown.as_deref().expect("markdown");
    let raw_parsed_adj = parse_pdf_document(&adjacent_fence_pdf, &CountedWork::default())
        .expect("parse raw adj fence PDF");
    assert_eq!(raw_parsed_adj.canonical_extraction().markdown, adj_md);
    let past_end_err = resolve_pdf_passage(
        &parsed_adj,
        Some(&adjacent_fence_pdf),
        &PassageRef {
            source_sha256: source_sha256(&adjacent_fence_pdf),
            extraction: pdf_id.clone(),
            start: 0,
            end: (adj_md.len() + 1) as u64,
            unit: RangeUnit::Utf8Bytes,
            page: None,
            excerpt: None,
        },
    )
    .expect_err("1 byte past combined_markdown.len() must fail");
    assert!(
        matches!(
            past_end_err,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::InvalidRange
        ),
        "got {past_end_err:?}"
    );

    // 6. Invalid resolve fails fast even when passages + selection are requested together.
    let bad_resolve = PassageRef {
        source_sha256: "0000000000000000000000000000000000000000000000000000000000000000"
            .to_owned(),
        extraction: pdf_id,
        start: 0,
        end: 3,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: None,
    };
    let fast_fail = pdf_page_formats_with_options(
        &parsed_adj,
        Some(&adjacent_fence_pdf),
        &FormatsRequest {
            passages: Some(Asked),
            ..FormatsRequest::default()
        },
        Some(&bad_resolve),
        Some(&PassageSelection {
            query: Some("normal".to_owned()),
            rank: Some(PassageRankMode::Keyword),
            max_tokens: Some(32),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: false,
        }),
        "https://example.test/adj-fence.pdf",
    )
    .expect_err("invalid resolve must reject combined request");
    assert!(
        matches!(
            fast_fail,
            ConvertError::PassageInvalid(ref d)
                if d.reason == PassageRejectionReason::SourceChanged
        ),
        "got {fast_fail:?}"
    );
}
