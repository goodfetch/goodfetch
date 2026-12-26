use std::collections::BTreeMap;
use std::io::{Cursor, Write as _};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason,
    DocumentTextStatus,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, HtmlKind, MarkdownFormat};
use serde_json::json;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::{
    ConvertError, ConvertInput, DocumentParseOptions, classify_convert_content_type, convert_bytes,
    document_page_formats, is_builtin_document_content_type, parse_document,
    validate_document_page_formats,
};

fn default_input<'a>(bytes: &'a [u8], fields: &'a BTreeMap<String, String>) -> ConvertInput<'a> {
    ConvertInput {
        bytes,
        content_type: None,
        filename: None,
        encoding: None,
        base_url: None,
        formats: None,
        fields,
        max_bytes: 1024 * 1024,
    }
}

#[test]
fn encoding_order_bom_beats_forced_header_and_meta() {
    let fields = BTreeMap::new();
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(
        r#"<!doctype html><html><head><meta charset="windows-1252"></head><body><article><p>Caf&#233; au lait — UTF-8 BOM</p></article></body></html>"#.as_bytes(),
    );
    let work = CountedWork::default();
    let mut input = default_input(&bytes, &fields);
    input.content_type = Some("text/html; charset=shift_jis");
    input.encoding = Some("windows-1252");
    input.formats = Some(ConvertFormats {
        text: Some(true),
        ..ConvertFormats::default()
    });

    let result = convert_bytes(&input, &work).expect("BOM resolves encoding");
    assert_eq!(result.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(result.encoding_source, Some(ConvertEncodingSource::Bom));
    assert!(
        result
            .text
            .as_deref()
            .unwrap_or_default()
            .contains("UTF-8 BOM")
    );
    assert_eq!(work.read(Row::PageParses), 1);
}

#[test]
fn encoding_order_forced_beats_header_and_meta() {
    let fields = BTreeMap::new();
    // windows-1252 bytes for "Café" (0xE9 = é)
    let bytes = b"<!doctype html><html><head><meta charset=\"utf-8\"></head><body><main><p>Caf\xe9</p></main></body></html>";
    let work = CountedWork::default();
    let mut input = default_input(bytes, &fields);
    input.content_type = Some("text/html; charset=utf-8");
    input.encoding = Some("windows-1252");
    input.formats = Some(ConvertFormats {
        text: Some(true),
        ..ConvertFormats::default()
    });

    let result = convert_bytes(&input, &work).expect("forced encoding wins over header/meta");
    assert_eq!(result.encoding.as_deref(), Some("windows-1252"));
    assert_eq!(result.encoding_source, Some(ConvertEncodingSource::Forced));
    assert!(
        result
            .text
            .as_deref()
            .unwrap_or_default()
            .contains("Caf\u{e9}")
    );
}

#[test]
fn encoding_order_header_charset_beats_meta_and_decodes_shift_jis() {
    let fields = BTreeMap::new();
    // Shift_JIS for "日本語" = 0x93 0xFA 0x96 0x7B 0x8C 0xEA
    let mut bytes =
        b"<!doctype html><html><head><meta charset=\"windows-1252\"></head><body><article><h1>"
            .to_vec();
    bytes.extend_from_slice(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA]);
    bytes.extend_from_slice(
        b"</h1><p>Shift JIS body text for extraction.</p></article></body></html>",
    );

    let work = CountedWork::default();
    let mut input = default_input(&bytes, &fields);
    input.content_type = Some("text/html; charset=shift_jis");
    input.formats = Some(ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        ..ConvertFormats::default()
    });

    let result = convert_bytes(&input, &work).expect("header charset decodes Shift_JIS");
    assert_eq!(result.encoding.as_deref(), Some("Shift_JIS"));
    assert_eq!(result.encoding_source, Some(ConvertEncodingSource::Header));
    assert!(
        result
            .text
            .as_deref()
            .unwrap_or_default()
            .contains("日本語")
    );
}

#[test]
fn late_html_meta_declaration_past_1024_byte_type_sample_is_honored() {
    let fields = BTreeMap::new();
    // Pad <head> with > 1,024 bytes of head-allowed comments/meta before declaring charset=shift_jis
    let padding = "<!-- padding for late head charset declaration -->\n".repeat(30);
    assert!(padding.len() > 1024);
    let mut bytes = format!(
        "<!doctype html><html><head>{padding}<meta charset=\"shift_jis\"></head><body><article><h1>"
    )
    .into_bytes();
    bytes.extend_from_slice(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA]);
    bytes.extend_from_slice(b"</h1><p>Late head charset content.</p></article></body></html>");

    let work = CountedWork::default();
    let mut input = default_input(&bytes, &fields);
    input.formats = Some(ConvertFormats {
        text: Some(true),
        ..ConvertFormats::default()
    });

    let result =
        convert_bytes(&input, &work).expect("late head meta charset past 1024 bytes works");
    assert_eq!(result.content_type, "text/html");
    assert_eq!(result.encoding.as_deref(), Some("Shift_JIS"));
    assert_eq!(result.encoding_source, Some(ConvertEncodingSource::Meta));
    assert!(
        result
            .text
            .as_deref()
            .unwrap_or_default()
            .contains("日本語")
    );
}

#[test]
fn unresolved_offline_bytes_fail_without_guessing() {
    let fields = BTreeMap::new();
    // Invalid UTF-8 byte 0x80 with no BOM, no forced encoding, no charset header, no <meta>
    let bytes = b"<!doctype html><html><body><p>Price: \x80 10</p></body></html>";
    let work = CountedWork::default();
    let input = default_input(bytes, &fields);

    let err = convert_bytes(&input, &work).expect_err("undeclared non-UTF-8 must fail offline");
    assert_eq!(
        err,
        ConvertError::EncodingUnresolved {
            content_type: "text/html".to_owned()
        }
    );
    assert_eq!(work.read(Row::PageParses), 0);
}

#[test]
fn relative_link_resolution_offline_and_never_invents_url_for_stdin() {
    let bytes = br#"<!doctype html><html><body><article><p>Read <a href="guide/start.html">Start</a></p></article></body></html>"#;
    let fields = BTreeMap::from([("link_text".to_owned(), "a".to_owned())]);

    // With base_url: resolves relative links offline.
    let work = CountedWork::default();
    let mut with_base = default_input(bytes, &fields);
    with_base.base_url = Some("https://docs.example.test/v1/index.html");
    with_base.formats = Some(ConvertFormats {
        markdown: Some(true),
        links: Some(true),
        ..ConvertFormats::default()
    });
    let resolved = convert_bytes(&with_base, &work).expect("converts with base_url");
    assert_eq!(
        resolved.base_url.as_deref(),
        Some("https://docs.example.test/v1/index.html")
    );
    let links = resolved.links.expect("links requested");
    assert_eq!(links.len(), 1);
    assert_eq!(
        links[0].url.as_deref(),
        Some("https://docs.example.test/v1/guide/start.html")
    );
    assert_eq!(resolved.fields.get("link_text"), Some(&json!("Start")));
    // Single HTML parse shared across formats and named fields!
    assert_eq!(work.read(Row::PageParses), 1);

    // Without base_url (e.g. stdin): NEVER invents a URL!
    let work_stdin = CountedWork::default();
    let mut stdin_input = default_input(bytes, &fields);
    stdin_input.formats = Some(ConvertFormats {
        links: Some(true),
        ..ConvertFormats::default()
    });
    let stdin_result = convert_bytes(&stdin_input, &work_stdin).expect("converts stdin");
    assert_eq!(stdin_result.base_url, None);
    let stdin_links = stdin_result.links.expect("links requested");
    assert_eq!(stdin_links[0].url, None);
    assert_eq!(stdin_links[0].href, "guide/start.html");
}

#[test]
fn rejects_unsupported_content_type_oversized_and_incompatible_options() {
    let fields = BTreeMap::new();
    let work = CountedWork::default();

    // Declared application/octet-stream stays declared even with .html filename.
    let mut octet = default_input(b"<html><body>hi</body></html>", &fields);
    octet.content_type = Some("application/octet-stream");
    octet.filename = Some("index.html");
    assert!(matches!(
        convert_bytes(&octet, &work),
        Err(ConvertError::Unsupported {
            content_type: Some(ref ct),
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        }) if ct == "application/octet-stream"
    ));

    // Oversized input rejected before parse.
    let mut oversized = default_input(b"<html><body>1234567890</body></html>", &fields);
    oversized.max_bytes = 8;
    assert!(matches!(
        convert_bytes(&oversized, &work),
        Err(ConvertError::LimitExceeded {
            actual: 36,
            limit: 8
        })
    ));

    // Reserved #-prefixed field refused.
    let bad_fields = BTreeMap::from([("#reserved".to_owned(), "p".to_owned())]);
    let bad_field_input = default_input(b"<html><body><p>ok</p></body></html>", &bad_fields);
    assert!(matches!(
        convert_bytes(&bad_field_input, &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::InvalidField,
            ..
        })
    ));

    // OCR requested explicitly fails with OcrAssetsUnavailable.
    let mut ocr_input = default_input(b"<html><body><p>ok</p></body></html>", &fields);
    ocr_input.formats = Some(ConvertFormats {
        ocr: Some(true),
        html: Some(HtmlKind::Raw),
        ..ConvertFormats::default()
    });
    assert!(matches!(
        convert_bytes(&ocr_input, &work),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            ..
        })
    ));
}

fn minimal_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
    let objects = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_owned(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n".to_owned(),
        "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_owned(),
        format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{stream}\nendstream\nendobj\n",
            stream.len()
        ),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for obj in &objects {
        offsets.push(out.len());
        out.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, opts).expect("start zip file");
            writer.write_all(data).expect("write zip data");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn unified_classifier_and_builtin_document_registry_cover_all_families() {
    assert!(!is_builtin_document_content_type("text/html"));
    assert!(!is_builtin_document_content_type("application/xhtml+xml"));
    assert!(!is_builtin_document_content_type("image/png"));
    assert!(!is_builtin_document_content_type(
        "application/octet-stream"
    ));
    assert!(!is_builtin_document_content_type(
        "application/x-mobipocket-ebook"
    ));

    for ct in [
        "application/pdf",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "application/rtf",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "text/csv",
        "application/rss+xml",
        "application/zip",
        "message/rfc822",
        "application/epub+zip",
        "application/x-fictionbook+xml",
        "text/markdown",
        "text/x-rust",
    ] {
        assert!(
            is_builtin_document_content_type(ct),
            "expected built-in document support for `{ct}`"
        );
    }

    assert_eq!(
        classify_convert_content_type(None, b"{\\rtf1\\ansi Hello}", None).0,
        "application/rtf"
    );
    assert_eq!(
        classify_convert_content_type(None, b"a,b\n1,2\n", Some("data.csv")).0,
        "text/csv"
    );
    assert_eq!(
        classify_convert_content_type(None, b"# Title\nBody\n", Some("README.md")).0,
        "text/markdown"
    );
    assert_eq!(
        classify_convert_content_type(None, b"fn main() {}\n", Some("main.rs")).0,
        "text/x-rust"
    );
    assert_eq!(
        classify_convert_content_type(None, b"<FictionBook></FictionBook>", None).0,
        "application/x-fictionbook+xml"
    );
}

fn convert_rtf_without_properties(metadata: Option<bool>) -> serde_json::Value {
    let fields = BTreeMap::new();
    let mut input = default_input(br"{\rtf1\ansi Hello}", &fields);
    input.formats = Some(ConvertFormats {
        text: Some(true),
        metadata,
        ..ConvertFormats::default()
    });
    let result = convert_bytes(&input, &CountedWork::default()).expect("RTF converts");
    serde_json::to_value(result).expect("serialize conversion")
}

#[rstest::rstest]
#[case::omitted(None)]
#[case::disabled(Some(false))]
fn convert_omits_unrequested_metadata(#[case] metadata: Option<bool>) {
    let result = convert_rtf_without_properties(metadata);
    assert_eq!(result["text"], "Hello");
    assert!(result.get("metadata").is_none());
}

#[test]
fn convert_reports_empty_metadata_fields_when_requested() {
    let result = convert_rtf_without_properties(Some(true));
    assert_eq!(
        result["metadata"],
        json!({
            "title": null, "description": null, "canonical": null, "lang": null,
            "open_graph": [], "twitter": [], "json_ld": [], "microdata": [], "meta": {}
        })
    );
}

#[test]
fn convert_bytes_dispatches_all_five_new_families_with_single_document_parse() {
    let fields = BTreeMap::new();
    let req_formats = Some(ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        metadata: Some(true),
        ..ConvertFormats::default()
    });

    // 1. Word (#4854): RTF
    let work = CountedWork::default();
    let mut rtf_in = default_input(b"{\\rtf1\\ansi Hello Word Family}", &fields);
    rtf_in.formats = req_formats;
    let rtf_res = convert_bytes(&rtf_in, &work).expect("RTF converts");
    assert_eq!(rtf_res.content_type, "application/rtf");
    assert!(
        rtf_res
            .text
            .as_deref()
            .unwrap_or("")
            .contains("Hello Word Family")
    );
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);

    // 2. Spreadsheet (#4855): XLSX
    let xlsx_bytes = make_zip(&[
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Q1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            br#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Price</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Widget</t></is></c><c r="B2"><v>42</v></c></row></sheetData></worksheet>"#,
        ),
    ]);
    let work = CountedWork::default();
    let mut xlsx_in = default_input(&xlsx_bytes, &fields);
    xlsx_in.filename = Some("sheet.xlsx");
    xlsx_in.formats = Some(ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        tables: Some(true),
        ..ConvertFormats::default()
    });
    let xlsx_res = convert_bytes(&xlsx_in, &work).expect("XLSX converts");
    assert!(xlsx_res.text.as_deref().unwrap_or("").contains("Widget"));
    assert_eq!(xlsx_res.tables.as_ref().map(Vec::len), Some(1));
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);

    // 3. Feeds (#4857): CSV (zero Dataset side effects)
    let work = CountedWork::default();
    let mut csv_in = default_input(b"name,score\nAlice,99\nBob,87\n", &fields);
    csv_in.filename = Some("scores.csv");
    csv_in.formats = Some(ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        tables: Some(true),
        ..ConvertFormats::default()
    });
    let csv_res = convert_bytes(&csv_in, &work).expect("CSV converts");
    assert_eq!(csv_res.content_type, "text/csv");
    assert!(csv_res.text.as_deref().unwrap_or("").contains("Alice"));
    assert_eq!(csv_res.tables.as_ref().map(Vec::len), Some(1));
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);

    // 4. Ebook (#4859): FictionBook 2
    let fb2 = br#"<?xml version="1.0" encoding="UTF-8"?><FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0"><description><title-info><book-title>Starlight</book-title></title-info></description><body><section><title><p>Chapter One</p></title><p>Ebook body paragraph.</p></section></body></FictionBook>"#;
    let work = CountedWork::default();
    let mut fb2_in = default_input(fb2, &fields);
    fb2_in.formats = req_formats;
    let fb2_res = convert_bytes(&fb2_in, &work).expect("FB2 converts");
    assert_eq!(fb2_res.content_type, "application/x-fictionbook+xml");
    assert!(
        fb2_res
            .text
            .as_deref()
            .unwrap_or("")
            .contains("Ebook body paragraph")
    );
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);

    // 5. Source (#4859): Rust code + cached ParsedDocument zero-second-parse check
    let work = CountedWork::default();
    let mut rs_in = default_input(b"pub fn answer() -> u32 {\n    42\n}\n", &fields);
    rs_in.filename = Some("lib.rs");
    rs_in.formats = req_formats;
    let rs_res = convert_bytes(&rs_in, &work).expect("Rust source converts");
    assert_eq!(rs_res.content_type, "text/x-rust");
    assert!(rs_res.markdown.as_deref().unwrap_or("").contains("```rust"));
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);

    // Cached ParsedDocument projects page.formats repeatedly with zero second parse.
    let cache_work = CountedWork::default();
    let page_req = FormatsRequest {
        markdown: Some(MarkdownFormat::Asked(Asked)),
        text: Some(Asked),
        ..FormatsRequest::default()
    };
    validate_document_page_formats("text/x-rust", &page_req).expect("valid page formats");
    let cached = parse_document(
        b"fn cached() {}\n",
        "text/x-rust",
        &DocumentParseOptions {
            filename: Some("cached.rs"),
            ..DocumentParseOptions::default()
        },
        &cache_work,
    )
    .expect("parse cached source");
    let pf1 = document_page_formats(&cached, &page_req, "https://example.test/cached.rs")
        .expect("first projection");
    let pf2 = document_page_formats(&cached, &page_req, "https://example.test/cached.rs")
        .expect("second projection");
    assert_eq!(pf1.text, pf2.text);
    assert_eq!(cached.text_status(), DocumentTextStatus::Present);
    assert_eq!(cache_work.read(Row::PageDocumentParses), 1);
    assert_eq!(cache_work.read(Row::PageParses), 0);
}

#[test]
fn archive_and_mail_recursive_dispatch_handles_pdfs_refusals_and_overlimit_nesting() {
    let fields = BTreeMap::new();
    let pdf_a = minimal_pdf("Nested Alpha Report");
    let pdf_b = minimal_pdf("Nested Beta Summary");
    let req_formats = Some(ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        metadata: Some(true),
        ..ConvertFormats::default()
    });

    // 1. Archive with 2 admitted nested PDFs, 1 nested HTML page, + 1 refused path-traversal entry.
    let zip_bytes = make_zip(&[
        ("docs/alpha.pdf", &pdf_a),
        ("../escape.pdf", b"blocked"),
        (
            "docs/note.html",
            b"<html><body><h1>Nested HTML</h1><p>Archive HTML body</p></body></html>",
        ),
        ("docs/beta.pdf", &pdf_b),
    ]);
    let zip_work = CountedWork::default();
    let mut zip_in = default_input(&zip_bytes, &fields);
    zip_in.filename = Some("bundle.zip");
    zip_in.formats = req_formats;
    let zip_res =
        convert_bytes(&zip_in, &zip_work).expect("archive converts with isolated refusal");
    assert_eq!(zip_res.content_type, "application/zip");
    let zip_text = zip_res.text.as_deref().unwrap_or("");
    assert!(zip_text.contains("Nested Alpha Report"), "{zip_text}");
    assert!(zip_text.contains("Nested Beta Summary"), "{zip_text}");
    assert!(zip_text.contains("Archive HTML body"), "{zip_text}");
    assert!(zip_text.contains("path_traversal"), "{zip_text}");
    assert_eq!(zip_res.omissions.len(), 1);
    // 1 archive envelope + 2 admitted nested PDFs; 1 nested HTML parse.
    assert_eq!(zip_work.read(Row::PageDocumentParses), 3);
    assert_eq!(zip_work.read(Row::PageParses), 1);

    // 2. Email (.eml) with 2 admitted nested PDFs + 1 refused traversal attachment.
    let eml = format!(
        "From: Alice <alice@example.test>\r\n\
         To: Bob <bob@example.test>\r\n\
         Subject: Quarterly Pack\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"BOUND\"\r\n\r\n\
         --BOUND\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n\
         Please review attached PDFs.\r\n\
         --BOUND\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"alpha.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         {}\r\n\
         --BOUND\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"../evil.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         {}\r\n\
         --BOUND\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"beta.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         {}\r\n\
         --BOUND--\r\n",
        encode_base64(&pdf_a),
        encode_base64(b"blocked"),
        encode_base64(&pdf_b),
    );
    let eml_work = CountedWork::default();
    let mut eml_in = default_input(eml.as_bytes(), &fields);
    eml_in.filename = Some("pack.eml");
    eml_in.formats = req_formats;
    let eml_res = convert_bytes(&eml_in, &eml_work).expect("eml converts with isolated refusal");
    assert_eq!(eml_res.content_type, "message/rfc822");
    let eml_text = eml_res.text.as_deref().unwrap_or("");
    assert!(
        eml_text.contains("Please review attached PDFs"),
        "{eml_text}"
    );
    assert!(eml_text.contains("Nested Alpha Report"), "{eml_text}");
    assert!(eml_text.contains("Nested Beta Summary"), "{eml_text}");
    assert!(eml_text.contains("path_traversal"), "{eml_text}");
    assert_eq!(eml_res.omissions.len(), 1);
    // 1 email envelope + 2 admitted nested PDFs; 0 HTML parses.
    assert_eq!(eml_work.read(Row::PageDocumentParses), 3);
    assert_eq!(eml_work.read(Row::PageParses), 0);

    // 3. Nested over-limit archive (9 nested ZIP levels > DEFAULT_MAX_DEPTH=8) fails closed.
    let mut nested = make_zip(&[("leaf.txt", b"too deep")]);
    for level in 0..8 {
        nested = make_zip(&[(&format!("layer_{level}.zip"), &nested)]);
    }
    let deep_work = CountedWork::default();
    let mut deep_in = default_input(&nested, &fields);
    deep_in.filename = Some("deep.zip");
    assert!(matches!(
        convert_bytes(&deep_in, &deep_work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        })
    ));
}

#[test]
fn unsupported_encrypted_and_malformed_inputs_fail_closed() {
    let fields = BTreeMap::new();
    let work = CountedWork::default();

    // Unsupported e-book (.mobi) fails closed with UnsupportedContentType.
    let mut mobi_bytes = vec![0u8; 72];
    mobi_bytes[60..68].copy_from_slice(b"BOOKMOBI");
    let mut mobi_in = default_input(&mobi_bytes, &fields);
    mobi_in.filename = Some("book.mobi");
    assert!(matches!(
        convert_bytes(&mobi_in, &work),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        })
    ));

    // Corrupt ZIP fails closed with UnreadableDocument.
    let mut bad_zip = default_input(b"PK\x03\x04corrupt-truncated-zip", &fields);
    bad_zip.filename = Some("broken.zip");
    assert!(matches!(
        convert_bytes(&bad_zip, &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    // Encrypted EPUB fails closed with UnreadableDocument.
    let encrypted_epub = make_zip(&[
        ("mimetype", b"application/epub+zip"),
        (
            "META-INF/encryption.xml",
            b"<encryption><EncryptedData/></encryption>",
        ),
    ]);
    let mut enc_in = default_input(&encrypted_epub, &fields);
    enc_in.filename = Some("drm.epub");
    assert!(matches!(
        convert_bytes(&enc_in, &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    // Binary ELF payload disguised with `.rs` extension fails closed.
    let mut elf_in = default_input(b"\x7FELF\x02\x01\x01\x00binary", &fields);
    elf_in.filename = Some("fake.rs");
    assert!(matches!(
        convert_bytes(&elf_in, &work),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        })
    ));
}
