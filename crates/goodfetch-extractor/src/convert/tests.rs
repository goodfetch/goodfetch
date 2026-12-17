use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason,
};
use goodfetch_protocol::page::HtmlKind;
use serde_json::json;

use super::{ConvertError, ConvertInput, convert_bytes};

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
