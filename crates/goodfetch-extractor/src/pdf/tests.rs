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
        raw.extend_from_slice(&vec![b'A'; 32]);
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

        let started = std::time::Instant::now();
        let parsed = parse_pdf_document(&bytes, &work).expect("wide bfrange array must not hang");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "wide bfrange array took too long: {:?}",
            started.elapsed()
        );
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
