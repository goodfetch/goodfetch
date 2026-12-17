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

use super::{
    PDF_EXTRACTOR_NAME, PDF_EXTRACTOR_VERSION, parse_pdf_document, pdf_extraction_identity,
    pdf_page_formats, pdf_page_formats_with_options, resolve_pdf_passage,
};
use crate::convert_error::ConvertError;
use crate::passages::source_sha256;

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

/// Seven-page PDF with identical accented (`café`, WinAnsi `\351`) passages on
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
        "BT /F1 12 Tf 72 680 Td (Repeated caf\\351 observation holds steady.) Tj ET\n",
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
    for (label, page3, expected_reason) in [
        ("scanned", PageSpec::Scanned, "scanned_no_selectable_text"),
        ("unreadable", PageSpec::CorruptStream, "unreadable_page"),
    ] {
        let pdf_bytes = seven_page_repeated_pdf(page3, Some("Audit v1"));
        let work = CountedWork::default();
        let parsed = parse_pdf_document(&pdf_bytes, &work).expect("parse 7-page PDF");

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
            .filter(|p| p.excerpt == "Repeated café observation holds steady.")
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
            "Repeated café observation holds steady."
        );
        assert_eq!(
            resolved_p7.excerpt,
            "Repeated café observation holds steady."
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
}

#[test]
fn pdf_passage_resolution_rejects_changed_source_mismatched_extraction_excerpt_and_missing_bytes() {
    let v1_bytes = seven_page_repeated_pdf(PageSpec::Scanned, Some("Audit v1"));
    // Identical extracted text on every page, but different `/Info` Title -> different source bytes.
    let v2_bytes = seven_page_repeated_pdf(PageSpec::Scanned, Some("Audit v2"));
    assert_ne!(source_sha256(&v1_bytes), source_sha256(&v2_bytes));

    let work = CountedWork::default();
    let parsed_v1 = parse_pdf_document(&v1_bytes, &work).expect("parse v1");
    let parsed_v2 = parse_pdf_document(&v2_bytes, &work).expect("parse v2");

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
        "BT /F1 12 Tf 72 680 Td (Repeated budget note with caf\\351 details.) Tj ET\n",
    );
    let page7 = concat!(
        "BT /F1 16 Tf 72 720 Td (Beta) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Repeated budget note with caf\\351 details.) Tj ET\n",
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
    let parsed = parse_pdf_document(&pdf_bytes, &work).expect("parse PDF");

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
            query: Some("budget café".to_owned()),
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
    assert!(!passages.chunks.is_empty());

    // Deterministic tie-breaking: page 2 appears before page 7 when scores match.
    let tied: Vec<_> = passages
        .passages
        .iter()
        .filter(|p| p.excerpt == "Repeated budget note with café details.")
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
    let parsed_cover = parse_pdf_document(&cover_pdf, &work).expect("parse cover PDF");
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
    let parsed_scanned = parse_pdf_document(&scanned_pdf, &work).expect("parse scanned PDF");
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
    assert!(scanned_passages.passages.is_empty());
    assert_eq!(scanned_passages.unavailable_ranges.len(), 1);
    assert_eq!(scanned_passages.unavailable_ranges[0].page, Some(1));

    // 3. Incompatible format combinations with `passages` fail before projection.
    for (req, expected_reason) in [
        (
            FormatsRequest {
                passages: Some(Asked),
                html: Some(HtmlFormat::Options(goodfetch_protocol::page::HtmlOptions {
                    kind: HtmlKind::Main,
                })),
                ..FormatsRequest::default()
            },
            ConvertUnsupportedReason::IncompatibleFormats,
        ),
        (
            FormatsRequest {
                passages: Some(Asked),
                ocr: Some(Asked),
                ..FormatsRequest::default()
            },
            ConvertUnsupportedReason::OcrAssetsUnavailable,
        ),
        (
            FormatsRequest {
                passages: Some(Asked),
                links: Some(Asked),
                ..FormatsRequest::default()
            },
            ConvertUnsupportedReason::IncompatibleFormats,
        ),
    ] {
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
    }
}
