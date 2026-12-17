//! Unit tests for the bounded offline PDF reader (spec #4755 / #4853).

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason, DocumentOmissionReason,
    DocumentPageStatus, DocumentTextStatus, LayoutBlockKind,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, HtmlKind, MarkdownFormat};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};

use super::{parse_pdf_document, pdf_page_formats};
use crate::convert::{ConvertError, ConvertInput, convert_bytes};

/// Builds an in-memory multi-page PDF with caller-specified page definitions.
enum TestPage<'a> {
    /// Text content stream using Helvetica `/F1`.
    Text(&'a str),
    /// Scanned page containing an Image `XObject` `/Im1` and no selectable text.
    Scanned,
    /// Blank page with no content stream.
    Blank,
    /// Corrupt `FlateDecode` content stream that fails strict decompression.
    CorruptStream,
}

fn build_pdf(pages: &[TestPage<'_>], title: Option<&str>, author: Option<&str>) -> Vec<u8> {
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
            TestPage::Text(ops) => {
                let stream_id =
                    doc.add_object(Stream::new(Dictionary::new(), ops.as_bytes().to_vec()));
                page_dict.set("Contents", stream_id);
            }
            TestPage::Scanned => {
                let stream_id = doc.add_object(Stream::new(
                    Dictionary::new(),
                    b"q 200 0 0 200 72 500 cm /Im1 Do Q".to_vec(),
                ));
                page_dict.set("Contents", stream_id);
            }
            TestPage::Blank => {}
            TestPage::CorruptStream => {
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

#[test]
fn pdf_preserves_page_order_distinguishes_text_scanned_blank_and_unreadable_and_counts_one_parse() {
    let page1 = concat!(
        "BT /F1 20 Tf 72 720 Td (Quarterly Report) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Revenue grew steadily across all regions.) Tj ET\n",
    );
    let page4 = "BT /F1 12 Tf 72 700 Td (Closing appendix notes.) Tj ET\n";
    let pdf_bytes = build_pdf(
        &[
            TestPage::Text(page1),
            TestPage::Scanned,
            TestPage::Blank,
            TestPage::Text(page4),
        ],
        Some("Annual Summary"),
        Some("Finance Team"),
    );

    let work = CountedWork::default();
    let result = convert_bytes(
        &ConvertInput {
            bytes: &pdf_bytes,
            content_type: Some("application/pdf"),
            filename: None,
            encoding: None,
            base_url: None,
            formats: Some(ConvertFormats {
                markdown: Some(true),
                text: Some(true),
                metadata: Some(true),
                per_page_markdown: Some(true),
                layout: Some(true),
                ..ConvertFormats::default()
            }),
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    )
    .expect("PDF converts cleanly");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(result.content_type, "application/pdf");
    assert_eq!(result.main_content, None);
    assert_eq!(result.text_status, Some(DocumentTextStatus::Present));
    assert!(result.text.as_deref().unwrap().contains("Quarterly Report"));
    assert!(
        result
            .text
            .as_deref()
            .unwrap()
            .contains("Closing appendix notes.")
    );
    assert!(
        result
            .markdown
            .as_deref()
            .unwrap()
            .contains("# Quarterly Report")
    );

    let meta = result.metadata.as_ref().expect("metadata present");
    assert_eq!(meta.title.as_deref(), Some("Annual Summary"));
    assert_eq!(
        meta.meta.get("author").map(String::as_str),
        Some("Finance Team")
    );

    let doc_pages = result.pages.as_ref().expect("pages present");
    assert_eq!(doc_pages.len(), 4);
    assert_eq!(doc_pages[0].page, 1);
    assert_eq!(doc_pages[0].status, DocumentPageStatus::Text);
    assert!(
        doc_pages[0]
            .markdown
            .as_deref()
            .unwrap()
            .contains("# Quarterly Report")
    );
    let layout = doc_pages[0].layout.as_ref().expect("layout requested");
    assert_eq!(layout.len(), 2);
    assert_eq!(layout[0].page, 1);
    assert_eq!(layout[0].index, 0);
    assert_eq!(layout[0].kind, LayoutBlockKind::Heading);
    assert_eq!(layout[0].text, "Quarterly Report");
    assert_eq!(layout[1].index, 1);
    assert_eq!(layout[1].kind, LayoutBlockKind::Paragraph);
    assert!(layout[0].y_centipt < layout[1].y_centipt);

    assert_eq!(doc_pages[1].page, 2);
    assert_eq!(doc_pages[1].status, DocumentPageStatus::Scanned);
    assert_eq!(
        doc_pages[1].omission_reason,
        Some(DocumentOmissionReason::ScannedNoSelectableText)
    );
    assert!(doc_pages[1].text.is_none());
    assert!(doc_pages[1].markdown.is_none());
    assert!(doc_pages[1].layout.is_none());

    assert_eq!(doc_pages[2].page, 3);
    assert_eq!(doc_pages[2].status, DocumentPageStatus::Blank);
    assert_eq!(
        doc_pages[2].omission_reason,
        Some(DocumentOmissionReason::BlankPage)
    );

    assert_eq!(doc_pages[3].page, 4);
    assert_eq!(doc_pages[3].status, DocumentPageStatus::Text);
    assert_eq!(
        doc_pages[3].text.as_deref(),
        Some("Closing appendix notes.")
    );

    assert_eq!(result.omissions.len(), 2);
    assert_eq!(result.omissions[0].page, Some(2));
    assert_eq!(
        result.omissions[0].reason,
        DocumentOmissionReason::ScannedNoSelectableText
    );
    assert_eq!(result.omissions[1].page, Some(3));
    assert_eq!(
        result.omissions[1].reason,
        DocumentOmissionReason::BlankPage
    );
}

#[test]
fn per_page_markdown_and_layout_are_independently_opt_in_and_repeated_reads_share_one_parse() {
    let pdf_bytes = build_pdf(
        &[TestPage::Text(
            "BT /F1 12 Tf 72 700 Td (Single parse check.) Tj ET",
        )],
        None,
        None,
    );
    let work = CountedWork::default();
    let parsed = parse_pdf_document(&pdf_bytes, &work).expect("parse once");

    let text_only = pdf_page_formats(
        &parsed,
        &FormatsRequest {
            text: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/doc.pdf",
    )
    .expect("text only");
    let page = &text_only.pages.as_ref().unwrap()[0];
    assert!(page.markdown.is_none(), "per_page_markdown not opted in");
    assert!(page.layout.is_none(), "layout not opted in");

    let md_only = pdf_page_formats(
        &parsed,
        &FormatsRequest {
            per_page_markdown: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/doc.pdf",
    )
    .expect("per_page_markdown only");
    let page = &md_only.pages.as_ref().unwrap()[0];
    assert!(page.markdown.is_some());
    assert!(page.layout.is_none());

    let layout_only = pdf_page_formats(
        &parsed,
        &FormatsRequest {
            layout: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/doc.pdf",
    )
    .expect("layout only");
    let page = &layout_only.pages.as_ref().unwrap()[0];
    assert!(page.markdown.is_none());
    assert!(page.layout.is_some());

    let repeated = pdf_page_formats(
        &parsed,
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            per_page_markdown: Some(Asked),
            layout: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/doc.pdf",
    )
    .expect("repeated combined read");
    assert!(repeated.markdown.is_some());
    assert!(repeated.text.is_some());

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
}

#[test]
fn scanned_only_pdf_reports_insufficient_text_without_enabling_ocr() {
    let pdf_bytes = build_pdf(&[TestPage::Scanned, TestPage::Blank], None, None);
    let work = CountedWork::default();
    let result = convert_bytes(
        &ConvertInput {
            bytes: &pdf_bytes,
            content_type: None,
            filename: Some("scan.pdf"),
            encoding: None,
            base_url: None,
            formats: Some(ConvertFormats {
                markdown: Some(true),
                text: Some(true),
                ..ConvertFormats::default()
            }),
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    )
    .expect("scanned PDF succeeds with explicit insufficient_text");

    assert_eq!(
        result.text_status,
        Some(DocumentTextStatus::InsufficientText)
    );
    assert_eq!(result.text.as_deref(), Some(""));
    assert_eq!(result.markdown.as_deref(), Some(""));
    assert_eq!(result.omissions.len(), 2);
}

#[test]
fn corrupt_middle_page_preserves_surrounding_pages_and_reports_unreadable_page() {
    let pdf_bytes = build_pdf(
        &[
            TestPage::Text("BT /F1 12 Tf 72 700 Td (Page One Intact) Tj ET"),
            TestPage::CorruptStream,
            TestPage::Text("BT /F1 12 Tf 72 700 Td (Page Three Intact) Tj ET"),
        ],
        None,
        None,
    );
    let work = CountedWork::default();
    let result = convert_bytes(
        &ConvertInput {
            bytes: &pdf_bytes,
            content_type: Some("application/pdf"),
            filename: None,
            encoding: None,
            base_url: None,
            formats: Some(ConvertFormats {
                text: Some(true),
                ..ConvertFormats::default()
            }),
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    )
    .expect("partial read succeeds with unreadable middle page");

    let pages = result.pages.as_ref().unwrap();
    assert_eq!(pages.len(), 3);
    assert_eq!(pages[0].page, 1);
    assert_eq!(pages[0].status, DocumentPageStatus::Text);
    assert_eq!(pages[0].text.as_deref(), Some("Page One Intact"));
    assert_eq!(pages[1].page, 2);
    assert_eq!(pages[1].status, DocumentPageStatus::Unreadable);
    assert_eq!(
        pages[1].omission_reason,
        Some(DocumentOmissionReason::UnreadablePage)
    );
    assert_eq!(pages[2].page, 3);
    assert_eq!(pages[2].status, DocumentPageStatus::Text);
    assert_eq!(pages[2].text.as_deref(), Some("Page Three Intact"));
    assert_eq!(result.omissions.len(), 1);
    assert_eq!(result.omissions[0].page, Some(2));
    assert_eq!(
        result.omissions[0].reason,
        DocumentOmissionReason::UnreadablePage
    );
}

#[test]
fn unreadable_pdf_incompatible_markdown_plus_html_and_ocr_fail_explicitly() {
    let valid_pdf = build_pdf(
        &[TestPage::Text("BT /F1 12 Tf 72 700 Td (Hello) Tj ET")],
        None,
        None,
    );

    // 1. Incompatible Markdown + raw HTML rejected before parsing (0 parses).
    let work = CountedWork::default();
    let incompatible = convert_bytes(
        &ConvertInput {
            bytes: &valid_pdf,
            content_type: Some("application/pdf"),
            filename: None,
            encoding: None,
            base_url: None,
            formats: Some(ConvertFormats {
                markdown: Some(true),
                html: Some(HtmlKind::Raw),
                ..ConvertFormats::default()
            }),
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    );
    assert!(matches!(
        incompatible,
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        })
    ));
    assert_eq!(work.read(Row::PageDocumentParses), 0);

    // 2. Requested OCR fails explicitly with OcrAssetsUnavailable (0 parses).
    let ocr = convert_bytes(
        &ConvertInput {
            bytes: &valid_pdf,
            content_type: Some("application/pdf"),
            filename: None,
            encoding: None,
            base_url: None,
            formats: Some(ConvertFormats {
                text: Some(true),
                ocr: Some(true),
                ..ConvertFormats::default()
            }),
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    );
    assert!(matches!(
        ocr,
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            ..
        })
    ));
    assert_eq!(work.read(Row::PageDocumentParses), 0);

    // 3. Corrupt PDF bytes fail with UnreadableDocument.
    let corrupt = convert_bytes(
        &ConvertInput {
            bytes: b"%PDF-1.7\nnot a valid pdf body at all",
            content_type: Some("application/pdf"),
            filename: None,
            encoding: None,
            base_url: None,
            formats: None,
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    );
    assert!(matches!(
        corrupt,
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    // 4. Declared application/octet-stream on a .pdf filename stays declared.
    let octet = convert_bytes(
        &ConvertInput {
            bytes: &valid_pdf,
            content_type: Some("application/octet-stream"),
            filename: Some("report.pdf"),
            encoding: None,
            base_url: None,
            formats: None,
            fields: &BTreeMap::new(),
            max_bytes: 10 * 1024 * 1024,
        },
        &work,
    );
    assert!(matches!(
        octet,
        Err(ConvertError::Unsupported {
            content_type: Some(ref ct),
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        }) if ct == "application/octet-stream"
    ));
}
