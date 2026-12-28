//! Unit tests for the bounded offline PDF reader (spec #4755 / #4853).

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason, DocumentOmissionReason,
    DocumentPageStatus, DocumentTextStatus, LayoutBlockKind,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, HtmlKind, MarkdownFormat};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};

use super::{PDF_CONTENT_TYPE, parse_pdf_document};
use crate::convert::{
    ConvertError, ConvertInput, DocumentParseOptions, convert_bytes, document_page_formats,
    parse_document,
};

/// Builds an in-memory multi-page PDF with caller-specified page definitions.
#[derive(Clone)]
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
    let parsed = parse_document(
        &pdf_bytes,
        PDF_CONTENT_TYPE,
        &DocumentParseOptions::default(),
        &work,
    )
    .expect("parse once");

    let text_only = document_page_formats(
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

    let md_only = document_page_formats(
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

    let layout_only = document_page_formats(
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

    let repeated = document_page_formats(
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

#[test]
fn layout_sort_handles_staggered_baselines_without_panicking() {
    use super::layout::build_layout_blocks;
    use super::stream::TextSpan;

    // 1. Minimal 3-span cycle that panics a non-transitive fuzzy-Y comparator.
    let cycle_spans = vec![
        TextSpan {
            x_pt: 100.0,
            top_y_pt: 0.0,
            width_pt: 30.0,
            font_size_pt: 12.0,
            text: "Right".to_owned(),
        },
        TextSpan {
            x_pt: 50.0,
            top_y_pt: 5.0,
            width_pt: 30.0,
            font_size_pt: 12.0,
            text: "Middle".to_owned(),
        },
        TextSpan {
            x_pt: 10.0,
            top_y_pt: 10.0,
            width_pt: 30.0,
            font_size_pt: 12.0,
            text: "Below".to_owned(),
        },
    ];
    let cycle_blocks = build_layout_blocks(1, &cycle_spans, 12.0);
    assert_ne!(
        cycle_blocks,
        [] as [goodfetch_protocol::convert::LayoutBlock; 0]
    );
    let joined: String = cycle_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(joined.contains("Middle Right"), "got: {joined}");
    assert!(joined.contains("Below"), "got: {joined}");

    // 2. 64 staggered spans across a 20 pt band (exact driftsort repro).
    let mut jitter_spans = Vec::with_capacity(64);
    for i in 0..64_u32 {
        let y = f64::from(i % 20);
        let x = f64::from((64 - i) * 7 % 200);
        jitter_spans.push(TextSpan {
            x_pt: x,
            top_y_pt: y,
            width_pt: 18.0,
            font_size_pt: 12.0,
            text: format!("w{i}"),
        });
    }
    let jitter_blocks = build_layout_blocks(1, &jitter_spans, 12.0);
    assert_ne!(
        jitter_blocks,
        [] as [goodfetch_protocol::convert::LayoutBlock; 0]
    );
}

#[test]
fn form_xobject_inheriting_parent_xobject_marks_page_scanned_not_blank() {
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
    // Form 1 omits `/Resources` completely and inherits `/Im1` from its page.
    let form_no_res = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        },
        b"q /Im1 Do Q".to_vec(),
    ));
    // Form 2 defines `/Font` only and inherits `/Im1` from its page `/XObject`.
    let form_font_only = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
            },
        },
        b"q /Im1 Do Q".to_vec(),
    ));

    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
        "XObject" => dictionary! {
            "Im1" => image_id,
            "FmNoRes" => form_no_res,
            "FmFontOnly" => form_font_only,
        },
    });

    let c1 = doc.add_object(Stream::new(Dictionary::new(), b"/FmNoRes Do".to_vec()));
    let c2 = doc.add_object(Stream::new(Dictionary::new(), b"/FmFontOnly Do".to_vec()));
    let p1 = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => resources_id,
        "Contents" => c1,
    });
    let p2 = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => resources_id,
        "Contents" => c2,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![p1.into(), p2.into()],
            "Count" => 2,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("save form inheritance PDF");

    let work = CountedWork::default();
    let result = convert_bytes(
        &ConvertInput {
            bytes: &bytes,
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
    .expect("PDF converts");

    assert_eq!(
        result.text_status,
        Some(DocumentTextStatus::InsufficientText)
    );
    let pages = result.pages.as_ref().expect("pages");
    assert_eq!(pages.len(), 2);
    for (idx, page) in pages.iter().enumerate() {
        assert_eq!(
            page.status,
            DocumentPageStatus::Scanned,
            "page {} should inherit parent /XObject and classify as Scanned",
            idx + 1
        );
        assert_eq!(
            page.omission_reason,
            Some(DocumentOmissionReason::ScannedNoSelectableText)
        );
    }
}

#[test]
fn encrypted_pdf_is_rejected_as_unreadable() {
    let mut doc = Document::with_version("1.5");
    let page_tree_id = doc.new_object_id();
    let content_id = doc.add_object(Stream::new(
        Dictionary::new(),
        b"BT (Secret) Tj ET".to_vec(),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => page_tree_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
    });
    doc.objects.insert(
        page_tree_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => page_tree_id,
    });
    doc.trailer.set("Root", catalog_id);
    // Standard security handler with non-empty owner/user hashes so lopdf
    // cannot decrypt with the empty password and leaves `doc.is_encrypted()`.
    let encrypt_id = doc.add_object(dictionary! {
        "Filter" => "Standard",
        "V" => 2,
        "R" => 3,
        "Length" => 128,
        "P" => -4_i64,
        "O" => Object::string_literal(vec![0xAB_u8; 32]),
        "U" => Object::string_literal(vec![0xCD_u8; 32]),
    });
    doc.trailer.set("Encrypt", encrypt_id);
    doc.trailer.set(
        "ID",
        vec![
            Object::string_literal(vec![0x11_u8; 16]),
            Object::string_literal(vec![0x22_u8; 16]),
        ],
    );

    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("save encrypted PDF");

    let work = CountedWork::default();
    let err = parse_pdf_document(&bytes, &work).expect_err("encrypted PDF must fail");
    assert!(
        matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ),
        "expected UnreadableDocument, got {err:?}"
    );
}

#[test]
fn decompression_bomb_tounicode_cmap_and_objstm_aggregate_limits_fail_closed() {
    let work = CountedWork::default();

    // 1. Single content stream decompression bomb (> 64 MiB uncompressed).
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let mut bomb = Stream::new(Dictionary::new(), vec![b' '; 65 * 1024 * 1024]);
        bomb.compress().expect("compress content bomb");
        let bomb_id = doc.add_object(bomb);
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => bomb_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save content bomb");

        let err = parse_pdf_document(&bytes, &work).expect_err("content bomb must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for content bomb, got {err:?}"
        );
    }

    // 2. Two inline font dicts each referencing a 40 MiB ToUnicode CMap (80 MiB > 64 MiB)
    // proves ToUnicode CMap decompression is charged against ParseBudget.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let mut cmap_bytes =
            b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n".to_vec();
        cmap_bytes.resize(40 * 1024 * 1024, b' ');
        cmap_bytes.extend_from_slice(b"\nendcmap\n");
        let mut cmap_stream = Stream::new(Dictionary::new(), cmap_bytes);
        cmap_stream.compress().expect("compress cmap");
        let cmap_id = doc.add_object(cmap_stream);

        let inline_font = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "ToUnicode" => cmap_id,
        };
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 700 Td (Hi) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! {
                    "F1" => Object::Dictionary(inline_font.clone()),
                    "F2" => Object::Dictionary(inline_font),
                },
            },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save cmap bomb");

        let err = parse_pdf_document(&bytes, &work).expect_err("aggregate CMap bomb must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for aggregate CMap bomb, got {err:?}"
        );
    }

    // 3. Five compressed 15 MiB ObjStm streams (75 MiB aggregate > 64 MiB, each < 16 MiB
    // per-stream cap) proves aggregate ObjStm load budget is enforced.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(Dictionary::new(), b"BT (Ok) Tj ET".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut payload = b"999 0 ".to_vec();
        payload.resize(15 * 1024 * 1024, b' ');
        payload.extend_from_slice(b"null");
        // `lopdf::Document::save_to` strips `/Type /ObjStm` on save, so write
        // a same-length placeholder type (`/DummyX`) and patch in-place to
        // preserve exact xref offsets.
        let mut template = Stream::new(
            dictionary! {
                "Type" => "DummyX",
                "N" => 1,
                "First" => 6,
            },
            payload,
        );
        template.compress().expect("compress ObjStm");
        for _ in 0..5 {
            doc.add_object(template.clone());
        }

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save ObjStm bomb");
        let needle = b"/DummyX";
        let mut patched = 0usize;
        for pos in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[pos..pos + needle.len()] == needle {
                bytes[pos..pos + needle.len()].copy_from_slice(b"/ObjStm");
                patched += 1;
            }
        }
        assert_eq!(patched, 5, "all 5 ObjStm markers patched in place");

        let err = parse_pdf_document(&bytes, &work).expect_err("aggregate ObjStm bomb must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for aggregate ObjStm bomb, got {err:?}"
        );
    }
}

#[test]
fn form_xobject_exponential_dag_page_limit_and_output_limit_fail_closed() {
    let work = CountedWork::default();

    // 1. Zero-byte Form XObject exponential DAG (`F0 -> 20x F1 -> ... -> 20x F6`).
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();

        let leaf_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            },
            Vec::new(),
        ));
        let mut child_id = leaf_id;
        for level in (0..6).rev() {
            let child_name = format!("F{}", level + 1);
            let ops = format!("/{child_name} Do\n").repeat(20);
            child_id = doc.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                    "Resources" => dictionary! {
                        "XObject" => dictionary! { child_name.as_str() => child_id },
                    },
                },
                ops.into_bytes(),
            ));
        }

        let content_id = doc.add_object(Stream::new(Dictionary::new(), b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "F0" => child_id },
            },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save Form DAG bomb");

        let err = parse_pdf_document(&bytes, &work).expect_err("Form DAG bomb must fail fast");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for Form DAG bomb, got {err:?}"
        );
    }

    // 2. Page count exceeding MAX_PDF_PAGES (2,001 blank pages).
    {
        let many_pages = vec![TestPage::Blank; super::MAX_PDF_PAGES + 1];
        let bytes = build_pdf(&many_pages, None, None);
        let err = parse_pdf_document(&bytes, &work).expect_err("2,001-page PDF must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for page count, got {err:?}"
        );
    }

    // 3. Extracted text exceeding MAX_PDF_OUTPUT_BYTES (16 MiB) rejected mid-stream.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        // One 64 KiB text Form XObject invoked 300 times -> ~19.2 MiB extracted text
        // from a tiny compressed PDF, hitting `remaining_raw_text` inside `push_span`.
        let chunk = format!("BT /F1 12 Tf 72 700 Td ({}) Tj ET", "A".repeat(65_536));
        let mut form = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            },
            chunk.into_bytes(),
        );
        form.compress().expect("compress text form");
        let form_id = doc.add_object(form);
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            "/Big Do\n".repeat(300).into_bytes(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
                "XObject" => dictionary! { "Big" => form_id },
            },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save output bomb");

        let err = parse_pdf_document(&bytes, &work).expect_err("output text bomb must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for output text bomb, got {err:?}"
        );
    }
}

#[test]
fn multi_pdf_batch_keeps_sibling_results_independent_of_unreadable_pdfs() {
    let valid_a = build_pdf(
        &[TestPage::Text(
            "BT /F1 12 Tf 72 700 Td (Sibling Alpha) Tj ET",
        )],
        Some("Alpha"),
        None,
    );
    let corrupt = b"%PDF-1.7\ncorrupted-payload".to_vec();
    let valid_b = build_pdf(
        &[
            TestPage::Text("BT /F1 12 Tf 72 700 Td (Sibling Beta P1) Tj ET"),
            TestPage::Scanned,
            TestPage::Text("BT /F1 12 Tf 72 700 Td (Sibling Beta P3) Tj ET"),
        ],
        Some("Beta"),
        None,
    );

    let work = CountedWork::default();
    let batch: Vec<_> = [&valid_a, &corrupt, &valid_b]
        .into_iter()
        .map(|bytes| {
            convert_bytes(
                &ConvertInput {
                    bytes,
                    content_type: Some("application/pdf"),
                    filename: None,
                    encoding: None,
                    base_url: None,
                    formats: Some(ConvertFormats {
                        text: Some(true),
                        metadata: Some(true),
                        ..ConvertFormats::default()
                    }),
                    fields: &BTreeMap::new(),
                    max_bytes: 10 * 1024 * 1024,
                },
                &work,
            )
        })
        .collect();

    let first = batch[0].as_ref().expect("first valid PDF succeeds");
    assert_eq!(first.text.as_deref(), Some("Sibling Alpha"));
    assert_eq!(
        first.metadata.as_ref().and_then(|m| m.title.as_deref()),
        Some("Alpha")
    );

    assert!(matches!(
        batch[1],
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    let third = batch[2].as_ref().expect("third valid PDF succeeds intact");
    assert!(third.text.as_deref().unwrap().contains("Sibling Beta P1"));
    assert!(third.text.as_deref().unwrap().contains("Sibling Beta P3"));
    let pages = third.pages.as_ref().expect("pages preserved");
    assert_eq!(pages.len(), 3);
    assert_eq!(pages[1].status, DocumentPageStatus::Scanned);
}

#[test]
fn f2_pdf_load_time_structural_bombs_are_rejected_without_oom() {
    let work = CountedWork::default();

    // (a) Single-ObjStm duplicate/overlapping offsets rejected as LimitExceeded.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(Dictionary::new(), b"BT (Ok) Tj ET".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);

        // Two objects pointing at the same offset 0 inside ObjStm.
        let header = b"500 0 501 0 ";
        let mut payload = header.to_vec();
        payload.extend_from_slice(b"(shared-payload)");
        let mut objstm = Stream::new(
            dictionary! {
                "Type" => "DummyX",
                "N" => 2,
                "First" => i64::try_from(header.len()).unwrap(),
            },
            payload,
        );
        objstm.compress().expect("compress duplicate-offset ObjStm");
        doc.add_object(objstm);

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save pdf");
        let needle = b"/DummyX";
        for pos in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[pos..pos + needle.len()] == needle {
                bytes[pos..pos + needle.len()].copy_from_slice(b"/ObjStm");
            }
        }

        let err = parse_pdf_document(&bytes, &work)
            .expect_err("duplicate ObjStm offsets must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for duplicate-offset ObjStm, got {err:?}"
        );
    }

    // (b1) Typeless ObjStm container (no /Type /ObjStm, only /N + /First) with
    // duplicate offsets is still caught and rejected as LimitExceeded.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(Dictionary::new(), b"BT (Ok) Tj ET".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => page_tree_id,
        });
        doc.trailer.set("Root", catalog_id);

        let header = b"600 0 601 0 ";
        let mut payload = header.to_vec();
        payload.extend_from_slice(b"(typeless-bomb)");
        let mut typeless_objstm = Stream::new(
            dictionary! {
                "N" => 2,
                "First" => i64::try_from(header.len()).unwrap(),
            },
            payload,
        );
        typeless_objstm
            .compress()
            .expect("compress typeless ObjStm");
        doc.add_object(typeless_objstm);

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save typeless ObjStm pdf");

        let err =
            parse_pdf_document(&bytes, &work).expect_err("typeless ObjStm bomb must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for typeless ObjStm, got {err:?}"
        );
    }

    // (b2) Indirect `/Length` pointing to an object not defined as a top-level
    // direct integer (e.g., compressed inside an ObjStm) is rejected at preflight.
    {
        let raw = b"%PDF-1.5\n\
1 0 obj\n<< /Length 99 0 R >>\nstream\nBT (Hi) Tj ET\nendstream\nendobj\n\
xref\n0 2\n0000000000 65535 f \n0000000009 00000 n \ntrailer\n<< /Size 2 /Root 1 0 R >>\nstartxref\n73\n%%EOF\n";
        let err = parse_pdf_document(raw, &work)
            .expect_err("indirect /Length referencing missing/compressed object must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for non-top-level indirect /Length, got {err:?}"
        );
    }

    // (c1) Overlapping top-level streams sharing one trailing `endstream` rejected.
    {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.4\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 64 >>\nstream\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Length 30 >>\nstream\n");
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \ntrailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );

        let err =
            parse_pdf_document(&raw, &work).expect_err("overlapping top-level streams must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for overlapping top-level streams, got {err:?}"
        );
    }

    // (c2) Integral `Object::Real` stream `/Length` (`10.0`) rejected at preflight.
    {
        let raw = b"%PDF-1.4\n\
1 0 obj\n<< /Length 10.0 >>\nstream\n0123456789\nendstream\nendobj\n\
xref\n0 2\n0000000000 65535 f \n0000000009 00000 n \ntrailer\n<< /Size 2 /Root 1 0 R >>\nstartxref\n68\n%%EOF\n";
        let err =
            parse_pdf_document(raw, &work).expect_err("Real /Length must be rejected at preflight");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for Real /Length, got {err:?}"
        );
    }

    // (d) `/Prev` chain > 16 sections rejected at preflight.
    {
        let mut raw = b"%PDF-1.4\n1 0 obj\n<< >>\nendobj\n".to_vec();
        for i in 0..18 {
            raw.extend_from_slice(format!("trailer\n<< /Size 2 /Prev {} >>\n", i * 10).as_bytes());
        }
        raw.extend_from_slice(b"%%EOF\n");
        let err = parse_pdf_document(&raw, &work)
            .expect_err("/Prev chain exceeding 16 sections must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for excessive /Prev chain, got {err:?}"
        );
    }

    // (e) `/Encrypt` with overlapping `obj` headers sharing one `endobj` rejected without OOM.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for i in 1..=200 {
            offsets.push(raw.len());
            raw.extend_from_slice(format!("{i} 0 obj\n").as_bytes());
        }
        raw.extend_from_slice(b"<< /Filter /Standard >>\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
        );
        for off in offsets {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(
            format!(
                "trailer\n<< /Size 201 /Root 1 0 R /Encrypt 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err = parse_pdf_document(&raw, &work)
            .expect_err("encrypted PDF with overlapping obj headers must fail at preflight");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for encrypted overlapping obj headers, got {err:?}"
        );
    }
}

#[test]
fn f3_and_f4_tounicode_cmap_amplification_bfrange_hang_dedup_and_info_caps() {
    let work = CountedWork::default();

    // (a1) 1-byte -> 256-code-unit ToUnicode CMap fails fast with LimitExceeded.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let target_256 = "4E00".repeat(256);
        let cmap_src = format!(
            "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
1 beginbfchar\n<41> <{target_256}>\nendbfchar\n\
endcmap\n"
        );
        let cmap_id = doc.add_object(Stream::new(Dictionary::new(), cmap_src.into_bytes()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "ToUnicode" => cmap_id,
        });
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            format!("BT /F1 12 Tf 72 700 Td ({}) Tj ET", "A".repeat(1_000)).into_bytes(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save 256-unit cmap bomb");

        let err = parse_pdf_document(&bytes, &work)
            .expect_err("256-code-unit CMap amplification must fail fast");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for 256-unit CMap, got {err:?}"
        );
    }

    // (a2) 64-code-unit CMap (within per-mapping cap) with 100 KB Tj string
    // expanding to ~19.2 MiB > MAX_PDF_OUTPUT_BYTES aborts incrementally with LimitExceeded.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let target_64 = "4E00".repeat(64);
        let cmap_src = format!(
            "begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
1 beginbfchar\n<41> <{target_64}>\nendbfchar\nendcmap\n"
        );
        let cmap_id = doc.add_object(Stream::new(Dictionary::new(), cmap_src.into_bytes()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "ToUnicode" => cmap_id,
        });
        let mut content = Stream::new(
            Dictionary::new(),
            format!("BT /F1 12 Tf 72 700 Td ({}) Tj ET", "A".repeat(100_000)).into_bytes(),
        );
        content.compress().expect("compress content");
        let content_id = doc.add_object(content);
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes)
            .expect("save 64-unit amplification pdf");

        let err = parse_pdf_document(&bytes, &work)
            .expect_err("64-unit CMap Tj expansion past MAX_PDF_OUTPUT_BYTES must fail fast");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for incremental CMap text cap, got {err:?}"
        );
    }

    // (b) `<00000000> <FFFFFFFF> [<0041>]` bfrange array completes in milliseconds
    // without hanging and decodes `<00000000>` to `A`.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let cmap_src =
            b"begincmap\n1 begincodespacerange\n<00000000> <FFFFFFFF>\nendcodespacerange\n\
1 beginbfrange\n<00000000> <FFFFFFFF> [<0041>]\nendbfrange\nendcmap\n";
        let cmap_id = doc.add_object(Stream::new(Dictionary::new(), cmap_src.to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Identity",
            "ToUnicode" => cmap_id,
        });
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 700 Td <00000000> Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save bfrange pdf");

        let parsed = parse_pdf_document(&bytes, &work).expect("wide bfrange array must not hang");
        assert_eq!(parsed.combined_text.trim(), "A");
    }

    // (c) Many inline fonts (500) sharing one `/ToUnicode` stream deduplicate
    // without OOM or duplicate decompression.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let cmap_src = b"begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
1 beginbfrange\n<00> <FF> <0000>\nendbfrange\nendcmap\n";
        let cmap_id = doc.add_object(Stream::new(Dictionary::new(), cmap_src.to_vec()));
        let mut fonts = Dictionary::new();
        for i in 0..500 {
            fonts.set(
                format!("F{i}"),
                Object::Dictionary(dictionary! {
                    "Type" => "Font",
                    "Subtype" => "Type1",
                    "BaseFont" => "Helvetica",
                    "ToUnicode" => cmap_id,
                }),
            );
        }
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F0 12 Tf 72 700 Td (SharedCMapOK) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => fonts },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save shared cmap pdf");

        let parsed =
            parse_pdf_document(&bytes, &work).expect("shared CMap across 500 fonts succeeds");
        assert_eq!(parsed.combined_text.trim(), "SharedCMapOK");
    }

    // (d) Oversized `/Info` strings are capped at MAX_PDF_INFO_STRING_BYTES (64 KiB)
    // and `/Subject` populates both `description` and `meta["subject"]`.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT (MetaTest) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let huge_title = "T".repeat(128 * 1024);
        let huge_subject = "S".repeat(128 * 1024);
        let info_id = doc.add_object(dictionary! {
            "Title" => Object::string_literal(huge_title),
            "Subject" => Object::string_literal(huge_subject),
        });
        doc.trailer.set("Info", info_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save huge info pdf");

        let parsed = parse_pdf_document(&bytes, &work).expect("oversized /Info capped cleanly");
        let title = parsed.metadata.title.as_deref().expect("title present");
        assert_eq!(title.len(), super::MAX_PDF_INFO_STRING_BYTES);
        let desc = parsed
            .metadata
            .description
            .as_deref()
            .expect("description present");
        assert_eq!(desc.len(), super::MAX_PDF_INFO_STRING_BYTES);
        assert_eq!(
            parsed.metadata.meta.get("subject").map(String::as_str),
            Some(desc)
        );
    }
}

#[test]
fn inline_image_ends_after_its_payload_even_with_delimiters_in_dictionary_strings() {
    let ops = concat!(
        r"q BI /W 1 /H 1 /CS /G /BPC 8 /Tag (nested (escaped \) ID EI BT (hidden) Tj ET)) ",
        r"/Params << /Name /ID /Hex <4944> /Nested << /Literal ( >> ID EI ) >> >> ",
        "ID X EI Q\nBT /F1 12 Tf 72 700 Td (After image) Tj ET",
    );
    let pdf = build_pdf(&[TestPage::Text(ops)], None, None);
    let parsed = parse_pdf_document(&pdf, &CountedWork::default()).expect("parse inline image");
    assert_eq!(parsed.combined_text.trim(), "After image");
}

#[test]
fn f5_and_f6_streaming_operands_inline_image_multi_filter_and_contents_order() {
    let work = CountedWork::default();

    // (a) Single-op excessive operands (`0 ` repeated 20,000 times + `Q`) rejected.
    {
        let mut ops = "0 ".repeat(20_000);
        ops.push('Q');
        let pdf = build_pdf(&[TestPage::Text(&ops)], None, None);
        let err = parse_pdf_document(&pdf, &work)
            .expect_err("single-op operand flood must fail with LimitExceeded");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for single-op operand flood, got {err:?}"
        );
    }

    // (b) Inline image `BI /F /Fl ID <flate-bomb> EI` skipped without decompressing,
    // marking `has_visual_content = true` (Scanned) and completing fast.
    {
        let mut bomb_stream = Stream::new(Dictionary::new(), vec![0u8; 4 * 1024 * 1024]);
        bomb_stream.compress().expect("compress inline image bomb");
        let mut ops = Vec::new();
        ops.extend_from_slice(b"q BI /W 1 /H 1 /CS /G /BPC 8 /F /Fl ID ");
        ops.extend_from_slice(&bomb_stream.content);
        ops.extend_from_slice(b"\nEI Q");

        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(Dictionary::new(), ops));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save inline image pdf");

        let parsed = parse_pdf_document(&bytes, &work).expect("inline image skipped safely");
        assert_eq!(parsed.pages.len(), 1);
        assert_eq!(parsed.pages[0].status, DocumentPageStatus::Scanned);
    }

    // (c) Multi-filter `[/FlateDecode /ASCIIHexDecode]` zero-output EOD bomb
    // charges stage 1 bytes across pages and rejects as LimitExceeded.
    {
        let mut stage1_payload = Vec::with_capacity(8 * 1024 * 1024);
        stage1_payload.push(b'>'); // Immediate ASCIIHexDecode EOD -> 0 output bytes!
        stage1_payload.resize(8 * 1024 * 1024, b' ');
        let mut compressed = Stream::new(Dictionary::new(), stage1_payload);
        compressed.compress().expect("compress multi-filter stage1");

        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let bomb_stream_id = doc.add_object(Stream::new(
            dictionary! {
                "Filter" => vec![Object::Name(b"FlateDecode".to_vec()), Object::Name(b"ASCIIHexDecode".to_vec())],
            },
            compressed.content,
        ));
        let mut kids = Vec::new();
        // 10 pages * 8 MiB stage1 = 80 MiB > 64 MiB aggregate budget.
        for _ in 0..10 {
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => page_tree_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => bomb_stream_id,
            });
            kids.push(page_id.into());
        }
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => 10,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save multi-filter bomb");

        let err = parse_pdf_document(&bytes, &work)
            .expect_err("multi-filter zero-output bomb must fail with LimitExceeded");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for multi-filter EOD bomb, got {err:?}"
        );
    }

    // (d) Mixed indirect + inline `/Contents` preserves exact array order, and
    // excessive `/Contents` array (> 1,024 entries) is rejected as LimitExceeded.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let s1 = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 720 Td (First) Tj ET".to_vec(),
        ));
        let s3 = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 680 Td (Third) Tj ET".to_vec(),
        ));
        let inline_s2 = Object::Stream(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 700 Td (Second) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => vec![s1.into(), inline_s2, s3.into()],
        });
        let mut budget = super::ParseBudget::new(
            super::MAX_PDF_DECOMPRESSED_BYTES,
            super::MAX_PDF_OUTPUT_BYTES,
        );
        let mut caches = super::resources::DocumentCaches::default();
        let outcome = super::stream::extract_raw_page(&doc, page_id, &mut budget, &mut caches)
            .expect("mixed /Contents succeeds");
        let super::stream::RawPageOutcome::Parsed { spans, .. } = outcome else {
            panic!("expected Parsed outcome");
        };
        let texts: Vec<&str> = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, vec!["First", "Second", "Third"]);

        // Excessive /Contents array (> 1,024) fails with LimitExceeded.
        let mut doc2 = Document::with_version("1.5");
        let pt2 = doc2.new_object_id();
        let tiny = doc2.add_object(Stream::new(Dictionary::new(), b" ".to_vec()));
        let many: Vec<Object> = (0..1_050).map(|_| tiny.into()).collect();
        let p2 = doc2.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pt2,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => many,
        });
        doc2.objects.insert(
            pt2,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p2.into()],
                "Count" => 1,
            }),
        );
        let c2 = doc2.add_object(dictionary! { "Type" => "Catalog", "Pages" => pt2 });
        doc2.trailer.set("Root", c2);
        let mut bytes2 = Vec::new();
        doc2.save_to(&mut bytes2).expect("save excessive /Contents");
        let err =
            parse_pdf_document(&bytes2, &work).expect_err("excessive /Contents array must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for >1024 /Contents, got {err:?}"
        );
    }
}

#[test]
fn f8_f9_f10_indirect_form_matrix_nonfinite_numbers_and_page_iter_cap() {
    let work = CountedWork::default();

    // (F8) Indirect `/Matrix` on a Form XObject is dereferenced and shifts layout
    // coordinates cleanly across repeated Form invocations with Form `/Resources`.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        // Indirect matrix shifting y by +100 pt so Form text appears ABOVE body text.
        let matrix_id = doc.add_object(Object::Array(vec![
            1.into(),
            0.into(),
            0.into(),
            1.into(),
            0.into(),
            700.into(),
        ]));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Matrix" => matrix_id,
                "Resources" => dictionary! { "Font" => dictionary! { "FF" => font_id } },
            },
            b"BT /FF 12 Tf 72 0 Td (TopForm) Tj ET".to_vec(),
        ));
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 100 Td (BottomPage) Tj ET\n/Fm1 Do\n/Fm1 Do\n".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
                "XObject" => dictionary! { "Fm1" => form_id },
            },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save indirect matrix pdf");

        let parsed = parse_pdf_document(&bytes, &work).expect("indirect Form /Matrix succeeds");
        let top_idx = parsed
            .combined_text
            .find("TopForm")
            .expect("TopForm extracted");
        let bottom_idx = parsed
            .combined_text
            .find("BottomPage")
            .expect("BottomPage extracted");
        assert!(
            top_idx < bottom_idx,
            "indirect /Matrix must shift TopForm (y=700) above BottomPage (y=100): {:?}",
            parsed.combined_text
        );
    }

    // (F9) Non-finite `f64` operands (320-digit real -> Infinity) and overflowing
    // matrix products (`1e200 * 1e200`) are ignored without poisoning subsequent spans.
    {
        let huge = "9".repeat(320);
        let big = format!("1{}", "0".repeat(200));
        let ops = format!(
            "q {huge} 0 0 {huge} 0 0 cm {big} 0 0 {big} 0 0 cm {big} 0 0 {big} 0 0 cm \
BT /F1 {huge} Tf {huge} TL {huge} Tz 72 700 Td (Survived) Tj ET Q"
        );
        let pdf = build_pdf(&[TestPage::Text(&ops)], None, None);
        let parsed = parse_pdf_document(&pdf, &work)
            .expect("non-finite f64 operands and matrix overflow must not poison extraction");
        assert!(
            parsed.combined_text.contains("Survived"),
            "subsequent span must survive non-finite operands: {:?}",
            parsed.combined_text
        );
    }

    // (F10) > 2,000 pages fails fast via `page_iter()` without materializing all pages.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let mut kids = Vec::with_capacity(super::MAX_PDF_PAGES + 1);
        for _ in 0..=super::MAX_PDF_PAGES {
            let pid = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => page_tree_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            });
            kids.push(pid.into());
        }
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => i64::try_from(super::MAX_PDF_PAGES + 1).unwrap(),
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save >2000 pages pdf");

        let err =
            parse_pdf_document(&bytes, &work).expect_err("PDF with >MAX_PDF_PAGES must fail fast");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for >MAX_PDF_PAGES, got {err:?}"
        );
    }
}

#[test]
fn b1_stray_and_postscript_delimiters_never_infinite_loop_in_preflight_objstm_or_cmap() {
    let work = CountedWork::default();

    // (a) Stray `}`, `{`, `)` in raw PDF bytes terminate immediately without looping.
    let err_close_brace =
        parse_pdf_document(b"%PDF-1.7\n}", &work).expect_err("truncated PDF with `}` must fail");
    assert!(matches!(
        err_close_brace,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
    let err_open_brace =
        parse_pdf_document(b"%PDF-1.7\n{", &work).expect_err("truncated PDF with `{` must fail");
    assert!(matches!(
        err_open_brace,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
    let err_close_paren =
        parse_pdf_document(b"%PDF-1.7\n)", &work).expect_err("truncated PDF with `)` must fail");
    assert!(matches!(
        err_close_paren,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // (b) Single-byte `{` / `}` / `)` ToUnicode CMap never hangs, and a legitimate
    // Adobe PostScript `{ ... } ifelse` ToUnicode CMap decodes text cleanly.
    {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let bad_cmap_id = doc.add_object(Stream::new(Dictionary::new(), b"{".to_vec()));
        let ps_cmap_src = b"/CIDInit /ProcSet findresource begin\n\
12 dict begin\n\
begincmap\n\
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
/CMapName /PostScript-Test def\n\
currentdict /CMapVersion known { /CMapVersion 1 def } { /CMapVersion 2 def } ifelse\n\
1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
1 beginbfchar\n<41> <005A>\nendbfchar\n\
endcmap\n";
        let ps_cmap_id = doc.add_object(Stream::new(Dictionary::new(), ps_cmap_src.to_vec()));
        let font_bad = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "ToUnicode" => bad_cmap_id,
        });
        let font_ps = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "ToUnicode" => ps_cmap_id,
        });
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F2 12 Tf 72 700 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_bad, "F2" => font_ps },
            },
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);

        // Also attach a valid ObjStm containing `{ ... }` in its body so
        // `count_objstm_body_tokens` proves it advances on `{` / `}` without hitting
        // the 250,000-token limit.
        let header = b"500 0 ";
        let mut objstm_payload = header.to_vec();
        objstm_payload.extend_from_slice(b"<< /Note (ok) >> { dup }");
        let objstm = Stream::new(
            dictionary! {
                "Type" => "DummyX",
                "N" => 1,
                "First" => i64::try_from(header.len()).unwrap(),
            },
            objstm_payload,
        );
        doc.add_object(objstm);

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes)
            .expect("save PostScript CMap + ObjStm pdf");
        let needle = b"/DummyX";
        for pos in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[pos..pos + needle.len()] == needle {
                bytes[pos..pos + needle.len()].copy_from_slice(b"/ObjStm");
            }
        }

        let parsed = parse_pdf_document(&bytes, &work)
            .expect("PostScript `{ ... }` in CMap and ObjStm must parse cleanly");
        assert_eq!(parsed.combined_text.trim(), "Z");
    }
}

#[test]
fn b2_and_n1_string_bypasses_pdf_offset_alignment_and_duplicate_length_before_nested_dict() {
    let work = CountedWork::default();

    // Helper: 200 overlapping `obj` headers + `/Encrypt` bomb body (without `%PDF-` header).
    let build_encrypt_overlap_body = |prefix_len: usize| -> Vec<u8> {
        let mut body = Vec::new();
        let mut offsets = Vec::new();
        for i in 1..=200 {
            offsets.push(prefix_len + body.len());
            body.extend_from_slice(format!("{i} 0 obj\n").as_bytes());
        }
        body.extend_from_slice(b"<< /Filter /Standard >>\nendobj\n");
        let xref_off = prefix_len + body.len();
        body.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
        );
        for off in offsets {
            body.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        body.extend_from_slice(
            format!(
                "trailer\n<< /Size 201 /Root 1 0 R /Encrypt 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        body
    };

    // (B2a) Unclosed `(((((` right after `%PDF-1.4\n` must NOT swallow the PDF.
    {
        let prefix = b"%PDF-1.4\n(((((\n";
        let mut raw = prefix.to_vec();
        raw.extend_from_slice(&build_encrypt_overlap_body(prefix.len()));
        let err = parse_pdf_document(&raw, &work)
            .expect_err("top-level unclosed `(` bypass must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for unclosed `(` bypass, got {err:?}"
        );
    }

    // (B2b) Balanced file-spanning string `999 0 obj (\n<entire PDF>\n) endobj\n`
    // closing after `%%EOF` must be rejected.
    {
        let prefix = b"%PDF-1.4\n999 0 obj (\n";
        let mut raw = prefix.to_vec();
        raw.extend_from_slice(&build_encrypt_overlap_body(prefix.len()));
        raw.extend_from_slice(b") endobj\n");
        let err = parse_pdf_document(&raw, &work)
            .expect_err("balanced string spanning past startxref/%%EOF must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for balanced file-spanning string, got {err:?}"
        );
    }

    // (B2c) Leading junk before `%PDF-` is skipped to match `lopdf`, so valid
    // PDFs with preamble still parse cleanly.
    {
        let valid = build_pdf(
            &[TestPage::Text(
                "BT /F1 12 Tf 72 700 Td (AfterPreamble) Tj ET",
            )],
            None,
            None,
        );
        let mut prefixed = b"JUNK(((<unclosed\n".to_vec();
        prefixed.extend_from_slice(&valid);
        let parsed = parse_pdf_document(&prefixed, &work)
            .expect("valid PDF after junk preamble must still parse");
        assert_eq!(parsed.combined_text.trim(), "AfterPreamble");
    }

    // (B2d) Unterminated literal `(` and hex `<` strings inside an object fail at preflight.
    {
        let unterminated_lit = b"%PDF-1.4\n1 0 obj (unterminated string";
        let err = parse_pdf_document(unterminated_lit, &work)
            .expect_err("unterminated literal string must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for unterminated literal string, got {err:?}"
        );

        let unterminated_hex = b"%PDF-1.4\n1 0 obj <414243";
        let err = parse_pdf_document(unterminated_hex, &work)
            .expect_err("unterminated hex string must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for unterminated hex string, got {err:?}"
        );
    }

    // (B2e) XRef normal offset pointing inside a literal string interval is rejected.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj (hello ");
        let inside_str_off = raw.len();
        raw.extend_from_slice(b"world) endobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{inside_str_off:010} 00000 n \n\
trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err = parse_pdf_document(&raw, &work)
            .expect_err("XRef offset inside literal string must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for XRef inside string interval, got {err:?}"
        );
    }

    // (B2f) Balanced string hiding line-anchored `N G obj` without `startxref`
    // (attempting `lopdf::reconstruct_xref_and_trailer` bypass) is rejected.
    {
        let raw = b"%PDF-1.4\n999 0 obj (\n1 0 obj\n<< /Type /Catalog >>\nendobj\n) endobj\n";
        let err = parse_pdf_document(raw, &work)
            .expect_err("string containing embedded line-start `N G obj` must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for string hiding object headers, got {err:?}"
        );
    }

    // (N1) Duplicate `/Length` followed by nested `<< >>` invalidates `/Length`
    // instead of keeping the earlier `DirectInt(10)`.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(
            b"1 0 obj\n<< /Length 10 /Length << >> >>\nstream\n0123456789\nendstream\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{off1:010} 00000 n \n\
trailer\n<< /Size 2 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err = parse_pdf_document(&raw, &work)
            .expect_err("duplicate `/Length` followed by nested `<< >>` must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for N1 duplicate `/Length << >>`, got {err:?}"
        );
    }
}

#[test]
fn b3_objstm_trailing_header_pairs_and_non_ascii_headers_are_rejected() {
    let work = CountedWork::default();

    let build_pdf_with_objstm = |n: i64, header: &[u8], body: &[u8]| -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 700 Td (ObjStmOk) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        doc.trailer.set("Root", catalog_id);

        let mut payload = header.to_vec();
        payload.extend_from_slice(body);
        let mut objstm = Stream::new(
            dictionary! {
                "Type" => "DummyX",
                "N" => n,
                "First" => i64::try_from(header.len()).unwrap(),
            },
            payload,
        );
        objstm.compress().expect("compress ObjStm");
        doc.add_object(objstm);

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save ObjStm pdf");
        let needle = b"/DummyX";
        for pos in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[pos..pos + needle.len()] == needle {
                bytes[pos..pos + needle.len()].copy_from_slice(b"/ObjStm");
            }
        }
        bytes
    };

    // (B3a) `/N 0` with 200 duplicate `(id, 0)` pairs hidden in `header`.
    {
        let mut header = Vec::new();
        for id in 500..700 {
            header.extend_from_slice(format!("{id} 0 ").as_bytes());
        }
        let body = format!("({})", "X".repeat(4096)).into_bytes();
        let bytes = build_pdf_with_objstm(0, &header, &body);
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("ObjStm with /N 0 and trailing header pairs must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for B3a /N 0 trailing pairs, got {err:?}"
        );
    }

    // (B3b) `/N 1` with 2 pairs in `header` (1 extra trailing pair).
    {
        let bytes = build_pdf_with_objstm(1, b"500 0 501 0 ", b"(one)");
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("ObjStm with trailing pair beyond /N must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for B3b trailing pair, got {err:?}"
        );
    }

    // (B3c) Non-ASCII Unicode whitespace (`\u{00A0}`) and non-UTF-8 bytes in header rejected.
    {
        let nbsp_header = "500\u{00A0}0 ".as_bytes();
        let bytes = build_pdf_with_objstm(1, nbsp_header, b"(nbsp)");
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("ObjStm header with Unicode whitespace must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for Unicode whitespace header, got {err:?}"
        );

        let non_utf8_header = b"500 0 \xFF\n";
        let bytes = build_pdf_with_objstm(1, non_utf8_header, b"(badutf8)");
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("ObjStm header with non-UTF-8 bytes must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for non-UTF-8 header, got {err:?}"
        );
    }

    // (B3d) Valid ObjStm with `%` comment and exact `/N 1` pair parses cleanly.
    {
        let bytes = build_pdf_with_objstm(1, b"% header comment\n500 0\n", b"<< /Ok true >>");
        let parsed = parse_pdf_document(&bytes, &work)
            .expect("valid ObjStm with % comment and exact /N pairs must succeed");
        assert_eq!(parsed.combined_text.trim(), "ObjStmOk");
    }
}

#[test]
fn b4_poisoned_direct_int_xref_stream_validation_and_fast_encrypt_rejection() {
    let work = CountedWork::default();

    // (B4a) Decoy `99 0 obj 0 endobj` + XRef-referenced `99 0 obj 65536.0 endobj`
    // poisons `direct_int_objects` and rejects indirect `/Length 99 0 R` at preflight.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        raw.extend_from_slice(b"99 0 obj\n0\nendobj\n");
        let off_real_99 = raw.len();
        raw.extend_from_slice(b"99 0 obj\n65536.0\nendobj\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 99 0 R >>\nstream\n");
        raw.extend_from_slice(&[b'A'; 64]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{off1:010} 00000 n \n99 1\n{off_real_99:010} 00000 n \n\
trailer\n<< /Size 100 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err = parse_pdf_document(&raw, &work)
            .expect_err("decoy 99 0 obj 0 + 99 0 obj 65536.0 must be rejected at preflight");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for B4a poisoned direct_int_objects, got {err:?}"
        );
    }

    // (B4b) Valid unique top-level indirect `/Length` with matching XRef offset succeeds.
    {
        let content = b"BT /F1 12 Tf 72 700 Td (IndirectLenOk) Tj ET";
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(b"4 0 obj\n<< /Length 5 0 R >>\nstream\n");
        raw.extend_from_slice(content);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(format!("5 0 obj\n{}\nendobj\n", content.len()).as_bytes());
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 6\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n\
{off3:010} 00000 n \n{off4:010} 00000 n \n{off5:010} 00000 n \n\
trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let parsed = parse_pdf_document(&raw, &work)
            .expect("valid unique top-level indirect /Length must succeed");
        assert_eq!(parsed.combined_text.trim(), "IndirectLenOk");
    }

    // (B4c) Unique decoy `5 0 obj 10 endobj` whose XRef entry points elsewhere is rejected.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(
            b"1 0 obj\n<< /Length 5 0 R >>\nstream\n0123456789\nendstream\nendobj\n",
        );
        raw.extend_from_slice(b"5 0 obj\n10\nendobj\n");
        let wrong_off = off1;
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{off1:010} 00000 n \n5 1\n{wrong_off:010} 00000 n \n\
trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err = parse_pdf_document(&raw, &work)
            .expect_err("indirect /Length with mismatched XRef offset must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for mismatched indirect /Length XRef offset, got {err:?}"
        );
    }

    // Helper: build a PDF 1.5+ cross-reference stream (`/Type /XRef`, Flate-compressed).
    let encode_xref_entry = |kind: u8, field2: u32, field3: u8| -> [u8; 6] {
        let f2 = field2.to_be_bytes();
        [kind, f2[0], f2[1], f2[2], f2[3], field3]
    };

    // (B4d) Compressed `/Type /XRef` stream pointing a normal entry inside a
    // stream payload is caught and rejected as LimitExceeded.
    {
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream_off = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");

        let off_xref = raw.len();
        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_xref_entry(0, 0, 255));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_xref_entry(
            1,
            u32::try_from(inside_stream_off).unwrap(),
            0,
        ));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off_xref).unwrap(), 0));
        // Pad with free entries so `Stream::compress()` genuinely applies FlateDecode.
        for _ in 4..20 {
            xref_data.extend_from_slice(&encode_xref_entry(0, 0, 0));
        }
        let mut xref_stream = Stream::new(Dictionary::new(), xref_data);
        xref_stream.compress().expect("compress XRef stream");
        assert!(
            xref_stream.is_compressed(),
            "test XRef stream must actually be Flate-compressed"
        );

        raw.extend_from_slice(
            format!(
                "3 0 obj\n<< /Type /XRef /Size 20 /W [1 4 1] /Root 1 0 R /Filter /FlateDecode /Length {} >>\nstream\n",
                xref_stream.content.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_stream.content);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off_xref}\n%%EOF\n").as_bytes(),
        );

        let err = parse_pdf_document(&raw, &work)
            .expect_err("/Type /XRef normal entry inside stream payload must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for /Type /XRef entry inside stream, got {err:?}"
        );
    }

    // (B4e) Valid unencrypted PDF using compressed `/Type /XRef` stream parses cleanly.
    {
        let content = b"BT /F1 12 Tf 72 700 Td (XRefStreamOk) Tj ET";
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(
            format!("4 0 obj\n<< /Length {} >>\nstream\n", content.len()).as_bytes(),
        );
        raw.extend_from_slice(content);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();

        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_xref_entry(0, 0, 255));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off2).unwrap(), 0));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off3).unwrap(), 0));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off4).unwrap(), 0));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off5).unwrap(), 0));
        for _ in 6..20 {
            xref_data.extend_from_slice(&encode_xref_entry(0, 0, 0));
        }
        let mut xref_stream = Stream::new(Dictionary::new(), xref_data);
        xref_stream.compress().expect("compress valid XRef stream");
        assert!(
            xref_stream.is_compressed(),
            "valid test XRef stream must actually be Flate-compressed"
        );

        raw.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /XRef /Size 20 /W [1 4 1] /Root 1 0 R /Filter /FlateDecode /Length {} >>\nstream\n",
                xref_stream.content.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_stream.content);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off5}\n%%EOF\n").as_bytes(),
        );

        let parsed = parse_pdf_document(&raw, &work)
            .expect("valid PDF with compressed /Type /XRef stream must succeed");
        assert_eq!(parsed.combined_text.trim(), "XRefStreamOk");
    }

    // (B4f) Encrypted PDF using `/Type /XRef` stream fast-rejects cleanly as
    // `UnreadableDocument` when structurally valid, and as `LimitExceeded` when
    // overlapping object definitions are present.
    {
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Filter /Standard /V 2 /R 3 >>\nendobj\n");
        let off2 = raw.len();
        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_xref_entry(0, 0, 255));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_xref_entry(1, u32::try_from(off2).unwrap(), 0));
        raw.extend_from_slice(
            format!(
                "2 0 obj\n<< /Type /XRef /Size 3 /W [1 4 1] /Root 1 0 R /Encrypt 1 0 R /Length {} >>\nstream\n",
                xref_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_data);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off2}\n%%EOF\n").as_bytes(),
        );

        let err = parse_pdf_document(&raw, &work)
            .expect_err("encrypted /Type /XRef PDF must fast-reject as UnreadableDocument");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::UnreadableDocument,
                    ..
                }
            ),
            "expected UnreadableDocument for clean encrypted /Type /XRef PDF, got {err:?}"
        );
    }
}

#[test]
fn b5_repeated_cached_form_xobject_hits_scanned_content_bytes_cap() {
    let work = CountedWork::default();
    let mut doc = Document::with_version("1.5");
    let page_tree_id = doc.new_object_id();

    // One 1 MiB Form XObject holding a single 1 MiB literal string (1 token per
    // invocation, no Tj text emitted -> zero output/span charge) invoked 100
    // times = 100 MiB > 64 MiB `MAX_PDF_SCANNED_CONTENT_BYTES`.
    let mut form_payload = Vec::with_capacity(1024 * 1024 + 2);
    form_payload.push(b'(');
    form_payload.resize(1024 * 1024 + 1, b'A');
    form_payload.push(b')');
    let mut form_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        },
        form_payload,
    );
    form_stream.compress().expect("compress 1 MiB Form XObject");
    let form_id = doc.add_object(form_stream);

    let content_id = doc.add_object(Stream::new(
        Dictionary::new(),
        "/Fm1 Do\n".repeat(100).into_bytes(),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => page_tree_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => form_id },
        },
        "Contents" => content_id,
    });
    doc.objects.insert(
        page_tree_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
    doc.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes)
        .expect("save cached Form XObject CPU bomb");

    let err = parse_pdf_document(&bytes, &work)
        .expect_err("100x 1 MiB cached Form XObject scan must hit scanned_content_bytes cap");
    assert!(
        matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            }
        ),
        "expected LimitExceeded for B5 scanned_content_bytes cap, got {err:?}"
    );
}

#[test]
fn r4_disp_b1_objstm_overlapping_span_amplification_is_rejected() {
    let work = CountedWork::default();

    let build_pdf_with_objstm = |n: i64, header: &[u8], body: &[u8]| -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let page_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 700 Td (ObjStmSpanOk) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => page_tree_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            page_tree_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => page_tree_id });
        let mut raw_objstm = Vec::with_capacity(header.len() + body.len());
        raw_objstm.extend_from_slice(header);
        raw_objstm.extend_from_slice(body);
        let mut objstm = Stream::new(
            dictionary! {
                "Type" => "DummyX",
                "N" => n,
                "First" => i64::try_from(header.len()).unwrap(),
            },
            raw_objstm,
        );
        objstm.compress().expect("compress ObjStm");
        doc.add_object(objstm);
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save ObjStm PDF");
        let needle = b"/DummyX";
        for pos in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[pos..pos + needle.len()] == needle {
                bytes[pos..pos + needle.len()].copy_from_slice(b"/ObjStm");
            }
        }
        bytes
    };

    // (1) Whitespace-shifted overlapping offsets pointing to one 64 KiB string.
    {
        let mut header = Vec::new();
        for i in 0..200usize {
            header.extend_from_slice(format!("{} {i} ", 500 + i).as_bytes());
        }
        let mut body = vec![b' '; 200];
        body.push(b'(');
        body.resize(200 + 1 + 65_536, b'A');
        body.push(b')');
        let bytes = build_pdf_with_objstm(200, &header, &body);
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("whitespace-shifted overlapping ObjStm offsets must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for whitespace-shifted ObjStm, got {err:?}"
        );
    }

    // (2) Comment-shifted overlapping offsets (`%%%...\n(...)`).
    {
        let mut header = Vec::new();
        for i in 0..50usize {
            header.extend_from_slice(format!("{} {i} ", 500 + i).as_bytes());
        }
        let mut body = vec![b'%'; 50];
        body.push(b'\n');
        body.extend_from_slice(b"(Payload)");
        let bytes = build_pdf_with_objstm(50, &header, &body);
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("comment-shifted overlapping ObjStm offsets must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for comment-shifted ObjStm, got {err:?}"
        );
    }

    // (3) Unclosed `[` shifted overlapping offsets (`[[[...(...)...]]]`).
    {
        let mut header = Vec::new();
        for i in 0..50usize {
            header.extend_from_slice(format!("{} {i} ", 500 + i).as_bytes());
        }
        let mut body = vec![b'['; 50];
        body.push(b'(');
        body.extend_from_slice(&[b'B'; 4096]);
        body.push(b')');
        body.extend_from_slice(&[b']'; 50]);
        let bytes = build_pdf_with_objstm(50, &header, &body);
        let err = parse_pdf_document(&bytes, &work)
            .expect_err("unclosed-bracket shifted overlapping ObjStm offsets must fail");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for unclosed-bracket ObjStm, got {err:?}"
        );
    }

    // (4) Unclosed `<<`, `(`, `<` crossing slice end are rejected.
    for (label, header, body) in [
        (
            "unclosed dict",
            b"500 0 501 6 ".as_slice(),
            b"<< /A (x) >>".as_slice(),
        ),
        (
            "unclosed literal",
            b"500 0 501 3 ".as_slice(),
            b"(ab(cd))".as_slice(),
        ),
        (
            "unclosed hex",
            b"500 0 501 3 ".as_slice(),
            b"<4142>".as_slice(),
        ),
    ] {
        let bytes = build_pdf_with_objstm(2, header, body);
        let err = parse_pdf_document(&bytes, &work)
            .expect_err(&format!("{label} crossing ObjStm slice boundary must fail"));
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for {label}, got {err:?}"
        );
    }

    // (5) Valid multi-object ObjStm with dicts, arrays, strings, hex, refs, and comments succeeds.
    {
        let obj0 =
            b"<< /K [1 -2 3.5 .25 0.0-1 true false null 1 0 R /Name#20Ok (a(b)\\)c) <4142>] >>\n";
        let obj1 = b"% QDF comment\n[<< /Nested (ok) >>]\n";
        let header = format!("500 0 501 {} ", obj0.len()).into_bytes();
        let mut body = Vec::new();
        body.extend_from_slice(obj0);
        body.extend_from_slice(obj1);
        let bytes = build_pdf_with_objstm(2, &header, &body);
        let parsed = parse_pdf_document(&bytes, &work)
            .expect("valid multi-object ObjStm with balanced direct objects must succeed");
        assert_eq!(parsed.combined_text.trim(), "ObjStmSpanOk");
    }
}

#[test]
fn r4_xref_stream_intervals_targets_and_handle_name_bypasses_are_rejected() {
    let work = CountedWork::default();
    let assert_limit = |res: Result<(), ConvertError>, label: &str| {
        let err = res.expect_err(&format!("{label} must fail preflight"));
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ),
            "expected LimitExceeded for {label}, got {err:?}"
        );
    };
    let encode_w141 = |kind: u8, field2: u32, field3: u8| -> [u8; 6] {
        let f2 = field2.to_be_bytes();
        [kind, f2[0], f2[1], f2[2], f2[3], field3]
    };

    // (1) rev B1-R4 / disp B2.1: Typeless XRef stream (no `/Type /XRef`, only `/Size` + `/W`)
    // pointing a normal entry inside stream 1's payload.
    {
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off_xref = raw.len();
        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_w141(0, 0, 255));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(inside_stream).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(off_xref).unwrap(), 0));
        raw.extend_from_slice(
            format!(
                "3 0 obj\n<< /Size 4 /W [1 4 1] /Root 1 0 R /Length {} >>\nstream\n",
                xref_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_data);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off_xref}\n%%EOF\n").as_bytes(),
        );
        assert_limit(super::preflight_pdf_bytes(&raw), "typeless XRef stream");
    }

    // (2) rev B1-R4 / disp B2.2: `/Type /XRef` stream carrying deeply nested `/Extra`
    // array must fail closed instead of dropping silently with `Ok(false)`.
    {
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off_xref = raw.len();
        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_w141(0, 0, 255));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(inside_stream).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(off_xref).unwrap(), 0));
        // Depth 20 exceeds `MAX_XREF_DICT_DEPTH` and must fail closed immediately.
        let deep = format!("{}{}", "[".repeat(20), "]".repeat(20));
        raw.extend_from_slice(
            format!(
                "3 0 obj\n<< /Type /XRef /Size 4 /W [1 4 1] /Extra {deep} /Root 1 0 R /Length {} >>\nstream\n",
                xref_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_data);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off_xref}\n%%EOF\n").as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "XRef dict depth overflow fail-closed",
        );
    }

    // (3) disp B2.3: `/W [1 5 1]` with leading `0x01` byte (`0x01_0000_00xx` truncating
    // into stream 1 in `lopdf::read_big_endian_integer`).
    {
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off_xref = raw.len();
        let encode_w151 = |kind: u8, hi: u8, field2: u32, field3: u8| -> [u8; 7] {
            let f2 = field2.to_be_bytes();
            [kind, hi, f2[0], f2[1], f2[2], f2[3], field3]
        };
        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_w151(0, 0, 0, 255));
        xref_data.extend_from_slice(&encode_w151(1, 0, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w151(1, 1, u32::try_from(inside_stream).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w151(1, 0, u32::try_from(off_xref).unwrap(), 0));
        raw.extend_from_slice(
            format!(
                "3 0 obj\n<< /Type /XRef /Size 4 /W [1 5 1] /Root 1 0 R /Length {} >>\nstream\n",
                xref_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_data);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off_xref}\n%%EOF\n").as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "XRef /W [1 5 1] truncation",
        );
    }

    // (4) disp B2.4: Uncompressed `xref\n0 0\n` subsection header with entries following.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 0\n0000000000 65535 f \n{off1:010} 00000 n \n{inside_stream:010} 00000 n \n\
trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(super::preflight_pdf_bytes(&raw), "xref 0 0 subsection");
    }

    // (5) rev B2-R4.1: DirectInt stream omitting `endstream` must still cover `[data_start, data_end)`.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{inside_stream:010} 00000 n \n\
trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "DirectInt missing endstream interval hole",
        );
    }

    // (6) rev B2-R4.2: IndirectRef `/Length 5 0 R` resolving to `0` (`< scanned_end`)
    // must still cover `[data_start, scanned_end)`.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 5 0 R >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(b"5 0 obj\n0\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{inside_stream:010} 00000 n \n\
5 1\n{off5:010} 00000 n \ntrailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "IndirectRef shorter than scanned_end interval hole",
        );
    }

    // (7) rev B3-R4: `/Prev` and `/XRefStm` pointing inside a balanced string literal
    // (prefixed with `x ` to avoid line-start `N G obj`).
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n(x ");
        let hidden_xref = raw.len();
        raw.extend_from_slice(
            b"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 2 /Root 1 0 R >>)\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{off1:010} 00000 n \n\
trailer\n<< /Size 2 /Root 1 0 R /Prev {hidden_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "/Prev pointing inside string literal",
        );
    }

    // (8) disp B3.1: `%xref` comment-hiding with `startxref` at `offset_of('%') + 1`.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Length 32 >>\nstream\n");
        let inside_stream = raw.len() + 4;
        raw.extend_from_slice(&[b'A'; 32]);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        raw.push(b'%');
        let hidden_xref = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{inside_stream:010} 00000 n \n\
trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{hidden_xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "%xref comment-hiding target",
        );
    }

    // (9) disp B3.2 / rev B3-R4.2: `correct_xref_offset` ±64-byte lookback into string.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        raw.extend_from_slice(
            b"1 0 obj (x xref\n0 1\n0000000000 65535 f \ntrailer<</Size 1/Root 1 0 R>>) endobj\n",
        );
        let after_paren = raw.iter().position(|&b| b == b')').unwrap() + 1;
        raw.extend_from_slice(format!("startxref\n{after_paren}\n%%EOF\n").as_bytes());
        assert_limit(
            super::preflight_pdf_bytes(&raw),
            "±64B correct_xref_offset lookback into string",
        );
    }

    // (10) disp B3.3: `% trailer << /Root 1 0 R /Encrypt 2 0 R >>` + overlapping objs (no startxref).
    {
        let raw = b"%PDF-1.4\n1 0 obj\n2 0 obj\n<< /Type /Catalog >>\nendobj\nendobj\n\
% trailer << /Root 1 0 R /Encrypt 2 0 R >>\n";
        assert_limit(
            super::preflight_pdf_bytes(raw),
            "commented encrypted trailer + overlapping objs",
        );
        // Even without overlapping objects, commented encrypted trailer with no startxref
        // fast-rejects cleanly as UnreadableDocument.
        let clean_enc = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n\
% trailer << /Root 1 0 R /Encrypt 2 0 R >>\n";
        let err = super::preflight_pdf_bytes(clean_enc)
            .expect_err("commented encrypted trailer must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::UnreadableDocument,
                    ..
                }
            ),
            "expected UnreadableDocument for commented encrypted trailer, got {err:?}"
        );
    }

    // (11) disp B4: `/Dummy /Type /Encrypt 3 0 R` in trailer must NOT hide `/Encrypt`.
    {
        let mut raw = b"%PDF-1.4\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{off1:010} 00000 n \n\
trailer\n<< /Size 2 /Root 1 0 R /Dummy /Type /Encrypt 3 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let err = parse_pdf_document(&raw, &work)
            .expect_err("/Dummy /Type /Encrypt must still trigger encrypted rejection");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::UnreadableDocument,
                    ..
                }
            ),
            "expected UnreadableDocument for /Dummy /Type /Encrypt, got {err:?}"
        );

        // (11b) `/Dummy /Type /Length 500000.0` must still reject Real `/Length`.
        let raw_len = b"%PDF-1.4\n1 0 obj\n<< /Dummy /Type /Length 500000.0 >>\nstream\n\nendstream\nendobj\n";
        assert_limit(
            super::preflight_pdf_bytes(raw_len),
            "/Dummy /Type /Length Real bypass",
        );
    }

    // (12) Typeless encrypted XRef stream fast-rejects as UnreadableDocument,
    // `/XRefStm` pointing inside stream fails, `startxref` at `interval.start - 1`
    // fails, and `%10 0 obj` comment-hidden object fails.
    {
        // Typeless encrypted XRef stream (no `/Type /XRef`, only `/Size` + `/W` + `/Encrypt`).
        let mut raw = b"%PDF-1.5\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Filter /Standard /V 2 /R 3 >>\nendobj\n");
        let off2 = raw.len();
        let mut xref_data = Vec::new();
        xref_data.extend_from_slice(&encode_w141(0, 0, 255));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(off1).unwrap(), 0));
        xref_data.extend_from_slice(&encode_w141(1, u32::try_from(off2).unwrap(), 0));
        raw.extend_from_slice(
            format!(
                "2 0 obj\n<< /Size 3 /W [1 4 1] /Root 1 0 R /Encrypt 1 0 R /Length {} >>\nstream\n",
                xref_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&xref_data);
        raw.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off2}\n%%EOF\n").as_bytes(),
        );
        let err = super::preflight_pdf_bytes(&raw)
            .expect_err("typeless encrypted XRef stream must fast-reject");
        assert!(
            matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::UnreadableDocument,
                    ..
                }
            ),
            "expected UnreadableDocument for typeless encrypted XRef stream, got {err:?}"
        );

        // `/XRefStm` pointing inside stream + `startxref` at `interval.start - 1`.
        let mut raw_stm = b"%PDF-1.5\n".to_vec();
        let off_s = raw_stm.len();
        raw_stm.extend_from_slice(b"1 0 obj\n<< /Length 48 >>\nstream\n");
        let stream_start = raw_stm.len();
        raw_stm.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n                   ");
        raw_stm.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw_stm.len();
        let mut with_xrefstm = raw_stm.clone();
        with_xrefstm.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{off_s:010} 00000 n \n\
trailer\n<< /Size 2 /Root 1 0 R /XRefStm {stream_start} >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&with_xrefstm),
            "/XRefStm pointing inside stream",
        );

        let mut before_stream = raw_stm;
        before_stream
            .extend_from_slice(format!("startxref\n{}\n%%EOF\n", stream_start - 1).as_bytes());
        assert_limit(
            super::preflight_pdf_bytes(&before_stream),
            "startxref at stream interval.start - 1",
        );

        // Comment-hidden object `%2 0 obj << /Length 500000.0 >> stream` targeted by `xref`.
        let mut raw_cmt = b"%PDF-1.4\n".to_vec();
        let off1 = raw_cmt.len();
        raw_cmt.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n%");
        let hidden_obj = raw_cmt.len();
        raw_cmt.extend_from_slice(b"2 0 obj << /Length 500000.0 >> stream\nendstream\nendobj\n");
        let xref_off = raw_cmt.len();
        raw_cmt.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{hidden_obj:010} 00000 n \n\
trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        assert_limit(
            super::preflight_pdf_bytes(&raw_cmt),
            "comment-hidden object targeted by xref",
        );
    }

    // (13) Valid PDF regressions: incremental `/Prev` chain, `%` comments, outline
    // `/Prev 1 0 R` ref, and zero-length direct + indirect streams all parse cleanly.
    {
        let content = b"BT /F1 12 Tf 72 700 Td (IncrementalPrevOk) Tj ET";
        let mut raw = b"%PDF-1.4\n% comment line\n".to_vec();
        let off1 = raw.len();
        raw.extend_from_slice(
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>\nendobj\n",
        );
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(
            format!("4 0 obj\n<< /Length {} >>\nstream\n", content.len()).as_bytes(),
        );
        raw.extend_from_slice(content);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(b"5 0 obj\n0\nendobj\n");
        let off6 = raw.len();
        raw.extend_from_slice(b"6 0 obj\n<< /Type /Outlines /Prev 1 0 R >>\nendobj\n");
        let off7 = raw.len();
        raw.extend_from_slice(b"7 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n");
        let off8 = raw.len();
        raw.extend_from_slice(b"8 0 obj\n<< /Length 5 0 R >>\nstream\n\nendstream\nendobj\n");
        let xref1 = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 9\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n\
{off3:010} 00000 n \n{off4:010} 00000 n \n{off5:010} 00000 n \n{off6:010} 00000 n \n\
{off7:010} 00000 n \n{off8:010} 00000 n \n\
trailer\n<< /Size 9 /Root 1 0 R >>\nstartxref\n{xref1}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let xref2 = raw.len();
        raw.extend_from_slice(
            format!(
                "xref\n0 1\n0000000000 65535 f \n\
trailer\n<< /Size 9 /Root 1 0 R /Prev {xref1} >>\nstartxref\n{xref2}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let parsed = parse_pdf_document(&raw, &work).expect(
            "valid incremental /Prev PDF with outline /Prev ref and 0-len streams must succeed",
        );
        assert_eq!(parsed.combined_text.trim(), "IncrementalPrevOk");
    }
}

#[test]
fn r5_disp_b1_whitespace_and_comment_shifted_xref_offsets_are_rejected() {
    use std::fmt::Write as _;

    // Space-shifted XRef offsets targeting the same `2 0 obj` via distinct byte offsets.
    let mut ws_pdf = b"%PDF-1.4\n".to_vec();
    let off1 = ws_pdf.len();
    ws_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
    let pad_start = ws_pdf.len();
    let shifts = 64usize;
    ws_pdf.extend(std::iter::repeat_n(b' ', shifts));
    ws_pdf.extend_from_slice(b"2 0 obj\n[0 0 0 0]\nendobj\n");
    let xref_off = ws_pdf.len();
    let mut xref = format!(
        "xref\n0 {}\n0000000000 65535 f \n{off1:010} 00000 n \n",
        shifts + 2
    );
    for shift in 0..shifts {
        let _ = writeln!(xref, "{:010} 00000 n ", pad_start + shift);
    }
    let _ = write!(
        xref,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
        shifts + 2
    );
    ws_pdf.extend_from_slice(xref.as_bytes());
    let ws_err = super::preflight_pdf_bytes(&ws_pdf)
        .expect_err("whitespace-shifted XRef offsets must be rejected");
    assert!(
        matches!(
            ws_err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            }
        ),
        "expected LimitExceeded for whitespace-shifted XRef offsets, got {ws_err:?}"
    );

    // Comment-newline-shifted XRef offsets (`%\n` runs pointing at each `\n`).
    let mut cmt_pdf = b"%PDF-1.4\n".to_vec();
    let off1 = cmt_pdf.len();
    cmt_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
    let mut nl_offsets = Vec::with_capacity(shifts);
    for _ in 0..shifts {
        cmt_pdf.push(b'%');
        nl_offsets.push(cmt_pdf.len());
        cmt_pdf.push(b'\n');
    }
    cmt_pdf.extend_from_slice(b"2 0 obj\n[0 0 0 0]\nendobj\n");
    let xref_off = cmt_pdf.len();
    let mut cmt_xref = format!(
        "xref\n0 {}\n0000000000 65535 f \n{off1:010} 00000 n \n",
        shifts + 2
    );
    for off in nl_offsets {
        let _ = writeln!(cmt_xref, "{off:010} 00000 n ");
    }
    let _ = write!(
        cmt_xref,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
        shifts + 2
    );
    cmt_pdf.extend_from_slice(cmt_xref.as_bytes());
    let cmt_err = super::preflight_pdf_bytes(&cmt_pdf)
        .expect_err("comment-newline-shifted XRef offsets must be rejected");
    assert!(
        matches!(
            cmt_err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            }
        ),
        "expected LimitExceeded for comment-newline-shifted XRef offsets, got {cmt_err:?}"
    );
}

#[test]
fn r5_disp_b2_unclosed_obj_with_xref_before_stream_data_is_rejected() {
    let payload = b"2 0 obj\n<< /Type /Catalog /Secret (HIDDEN_IN_STREAM) >>\nendobj\n ";
    let mut raw = b"%PDF-1.4\n".to_vec();
    let off1 = raw.len();
    raw.extend_from_slice(format!("1 0 obj\n<< /Length {} >>\nstream\n", payload.len()).as_bytes());
    let data_start = raw.len();
    raw.extend_from_slice(payload);
    // Intentionally omit `endobj` on object 1 so `in_obj` stays open until EOF.
    raw.extend_from_slice(b"\nendstream\n");
    let xref_off = raw.len();
    let shifted_off = data_start - 1;
    raw.extend_from_slice(
        format!(
            "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{shifted_off:010} 00000 n \n\
trailer\n<< /Size 3 /Root 2 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
        )
        .as_bytes(),
    );
    let err = super::preflight_pdf_bytes(&raw)
        .expect_err("unclosed obj + XRef at data_start - 1 must be rejected");
    assert!(
        matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            }
        ),
        "expected LimitExceeded for unclosed obj + shifted stream XRef, got {err:?}"
    );
}

#[test]
fn r5_disp_b3_conforming_twenty_bookmark_outline_pdf_parses_cleanly() {
    use std::fmt::Write as _;

    let work = CountedWork::default();
    let content = b"BT /F1 12 Tf 72 700 Td (OutlineBookmarksOk) Tj ET";
    let bookmark_count = 20usize;
    let first_item_id = 6usize;
    let last_item_id = first_item_id + bookmark_count - 1;

    let mut raw = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(last_item_id);

    offsets.push(raw.len());
    raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>\nendobj\n");
    offsets.push(raw.len());
    raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    offsets.push(raw.len());
    raw.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>\nendobj\n",
    );
    offsets.push(raw.len());
    raw.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", content.len()).as_bytes());
    raw.extend_from_slice(content);
    raw.extend_from_slice(b"\nendstream\nendobj\n");
    offsets.push(raw.len());
    raw.extend_from_slice(
        format!(
            "5 0 obj\n<< /Type /Outlines /First {first_item_id} 0 R /Last {last_item_id} 0 R /Count {bookmark_count} >>\nendobj\n"
        )
        .as_bytes(),
    );
    for idx in 0..bookmark_count {
        let id = first_item_id + idx;
        offsets.push(raw.len());
        let mut entry = format!("{id} 0 obj\n<< /Title (Section {idx}) /Parent 5 0 R");
        if idx > 0 {
            let _ = write!(entry, " /Prev {} 0 R", id - 1);
        }
        if idx + 1 < bookmark_count {
            let _ = write!(entry, " /Next {} 0 R", id + 1);
        }
        entry.push_str(" >>\nendobj\n");
        raw.extend_from_slice(entry.as_bytes());
    }

    let xref_off = raw.len();
    let total_objs = offsets.len() + 1;
    let mut xref = format!("xref\n0 {total_objs}\n0000000000 65535 f \n");
    for off in offsets {
        let _ = writeln!(xref, "{off:010} 00000 n ");
    }
    let _ = write!(
        xref,
        "trailer\n<< /Size {total_objs} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
    );
    raw.extend_from_slice(xref.as_bytes());

    let parsed = parse_pdf_document(&raw, &work)
        .expect("conforming 20-bookmark PDF with 19 outline /Prev refs must parse cleanly");
    assert_eq!(parsed.combined_text.trim(), "OutlineBookmarksOk");

    // Trailer/XRef dicts exceeding MAX_PDF_XREF_SECTIONS `/Prev` keys still fail closed,
    // even when `/Prev` precedes `/Type /XRef` in an XRef stream dictionary.
    let mut excess_prev = b"%PDF-1.5\n1 0 obj\n<< ".to_vec();
    for _ in 0..17 {
        excess_prev.extend_from_slice(b"/Prev 10 ");
    }
    excess_prev.extend_from_slice(
        b"/Type /XRef /Size 2 /W [1 4 1] /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    let err = super::preflight_pdf_bytes(&excess_prev)
        .expect_err("excessive /Prev keys in XRef stream dict must still be rejected");
    assert!(
        matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::LimitExceeded,
                ..
            }
        ),
        "expected LimitExceeded for excessive XRef /Prev keys, got {err:?}"
    );
}

#[test]
fn r6_disp_b1_same_obj_id_repeated_and_shifted_xref_offsets_are_linear() {
    use std::fmt::Write as _;

    // Verify exact equivalence of batch canonicalization against `skip_ws_and_comments`
    // across whitespace, `\r`, `\n`, `%` comments, interleaved ` % %` runs, and EOF/OOB.
    let probe = b"  % cmt\r\n\t % % % abc\n2 0 obj % tail";
    let entries: Vec<(u32, usize)> = (0..=probe.len() + 2).map(|o| (2, o)).collect();
    let (unique, batch) = super::xref::canonicalize_xref_offsets(probe, &entries);
    for (&off, &got) in unique.iter().zip(&batch) {
        assert_eq!(
            got,
            super::raw_lex::skip_ws_and_comments(probe, off),
            "batch canonicalization mismatch at offset {off}"
        );
    }

    // Repeated `(2, pad_start)` AND shifted `(2, pad_start + k)` same-`obj_id` entries
    // over a 250 KB whitespace + `%\n` + interleaved ` %` run must finish in linear time.
    let mut raw = b"%PDF-1.4\n".to_vec();
    let off1 = raw.len();
    raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
    let ws_start = raw.len();
    let ws_len = 200_000usize;
    raw.extend(std::iter::repeat_n(b' ', ws_len));
    let mut nl_offsets = Vec::with_capacity(2_000);
    for _ in 0..2_000 {
        raw.push(b'%');
        nl_offsets.push(raw.len());
        raw.push(b'\n');
    }
    raw.extend_from_slice(b"2 0 obj\n[0 0]\nendobj\n");

    let xref_off = raw.len();
    let mut xref = format!("xref\n0 2\n0000000000 65535 f \n{off1:010} 00000 n \n");
    // 10,000 repeated `(2, ws_start)` + 5,000 shifted `(2, ws_start + k)` + 2,000 `%\n` offsets.
    for _ in 0..10_000 {
        let _ = writeln!(xref, "2 1\n{ws_start:010} 00000 n ");
    }
    for k in 0..5_000 {
        let _ = writeln!(xref, "2 1\n{:010} 00000 n ", ws_start + k);
    }
    for off in nl_offsets {
        let _ = writeln!(xref, "2 1\n{off:010} 00000 n ");
    }
    let _ = write!(
        xref,
        "trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
    );
    raw.extend_from_slice(xref.as_bytes());

    // Without linear-time batch canonicalization this payload exceeds nextest's
    // quick-profile slow/kill timeout (~15 s); with it, preflight finishes in ms.
    super::preflight_pdf_bytes(&raw)
        .expect("same-obj_id repeated/shifted valid XRef entries must pass preflight");
}
