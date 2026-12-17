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
