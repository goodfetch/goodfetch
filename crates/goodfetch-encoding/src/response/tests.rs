//! Response-body canonical WHATWG Encoding resolution in ADR 0119's exact
//! `Response.text()` precedence: recognized navigation document encoding,
//! BOM, `Content-Type` charset, HTML `<meta>` prescan or leading XML
//! declaration, then UTF-8.
//! Covers: `story:11-85`

use encoding_rs::{Encoding, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use rstest::rstest;

use super::{canonical_label, response_encoding};

/// 日本語 in `Shift_JIS`.
const SHIFT_JIS_BYTES: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

/// `é` in windows-1252.
const E_ACUTE: u8 = 0xE9;

fn with_shift_jis(head: &str, tail: &str) -> Vec<u8> {
    [head.as_bytes(), &SHIFT_JIS_BYTES, tail.as_bytes()].concat()
}

fn with_e_acute(head: &str, tail: &str) -> Vec<u8> {
    [head.as_bytes(), &[E_ACUTE], tail.as_bytes()].concat()
}

#[rstest]
#[case::utf8_alias("utf8", Some("UTF-8"))]
#[case::shift_jis_alias("sjis", Some("Shift_JIS"))]
#[case::latin1_maps_to_windows_1252("latin1", Some("windows-1252"))]
#[case::ascii_maps_to_windows_1252("ascii", Some("windows-1252"))]
#[case::trimmed_whitespace("  ISO-8859-1 \t", Some("windows-1252"))]
#[case::replacement("csiso2022kr", Some("replacement"))]
#[case::x_user_defined("x-user-defined", Some("x-user-defined"))]
#[case::unrecognized("no-such-encoding", None)]
#[case::empty("", None)]
fn canonical_label_normalizes_whatwg_aliases(#[case] input: &str, #[case] expected: Option<&str>) {
    assert_eq!(canonical_label(input), expected);
}

#[test]
fn recognized_document_encoding_wins_over_bom_and_content_type_and_normalizes_alias() {
    let body = [
        b"\xEF\xBB\xBF".as_slice(),
        b"<p>",
        &SHIFT_JIS_BYTES,
        b"</p>",
    ]
    .concat();

    let encoding = response_encoding(&body, Some("sjis"), Some("text/html; charset=utf-8"));

    assert_eq!(encoding, SHIFT_JIS);
    assert_eq!(encoding.name(), "Shift_JIS");
}

#[test]
fn unrecognized_document_encoding_falls_through_to_bom_header_meta_and_utf8() {
    let bom_body = [b"\xFF\xFE".as_slice(), b"a\x00"].concat();
    assert_eq!(
        response_encoding(
            &bom_body,
            Some("no-such-encoding"),
            Some("text/plain; charset=windows-1252")
        ),
        UTF_16LE
    );

    assert_eq!(
        response_encoding(
            &SHIFT_JIS_BYTES,
            Some("no-such-encoding"),
            Some("text/plain; charset=Shift_JIS")
        ),
        SHIFT_JIS
    );

    let meta_body = with_e_acute("<meta charset=\"windows-1252\"><p>", "</p>");
    assert_eq!(
        response_encoding(&meta_body, Some("no-such-encoding"), Some("text/html")),
        WINDOWS_1252
    );

    assert_eq!(
        response_encoding(&[0xFF, 0xFE_u8 ^ 0x01], Some("no-such-encoding"), None),
        UTF_8
    );
}

#[rstest]
#[case::utf8_bom(b"\xEF\xBB\xBFcaf\xC3\xA9".as_slice(), UTF_8)]
#[case::utf16le_bom(b"\xFF\xFEa\x00".as_slice(), UTF_16LE)]
#[case::utf16be_bom(b"\xFE\xFF\x00a".as_slice(), UTF_16BE)]
fn bom_wins_over_content_type_charset(#[case] body: &[u8], #[case] expected: &'static Encoding) {
    let encoding = response_encoding(body, None, Some("text/plain; charset=windows-1252"));

    assert_eq!(encoding, expected);
}

#[rstest]
#[case::plain("text/plain; charset=Shift_JIS", SHIFT_JIS)]
#[case::quoted("text/plain; charset=\"shift_jis\"", SHIFT_JIS)]
#[case::mixed_case_multi_param("text/plain; format=flowed; Charset=sjis", SHIFT_JIS)]
#[case::latin1_is_windows_1252("text/html; charset=latin1", WINDOWS_1252)]
fn legacy_content_type_charset_selects_canonical_encoding(
    #[case] content_type: &str,
    #[case] expected: &'static Encoding,
) {
    let encoding = response_encoding(&SHIFT_JIS_BYTES, None, Some(content_type));

    assert_eq!(encoding, expected);
}

#[rstest]
#[case::charset_attribute(
    "<!doctype html><html><head><meta charset=\"shift_jis\"><title>",
    "</title>"
)]
#[case::pragma(
    "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=Shift_JIS\"><title>",
    "</title>"
)]
#[case::late_among_head_tags(
    &format!(
        "<html><head>{}<meta charset=sjis><title>",
        "<meta name=k content=v>".repeat(50)
    ),
    "</title>"
)]
fn html_meta_prescan_selects_encoding(#[case] head: &str, #[case] tail: &str) {
    let body = with_shift_jis(head, tail);

    let encoding = response_encoding(&body, None, Some("text/html"));

    assert_eq!(encoding, SHIFT_JIS);
}

#[test]
fn invalid_content_type_charset_falls_through_to_html_meta() {
    let body = with_e_acute("<meta charset=\"windows-1252\"><p>", "</p>");

    let encoding = response_encoding(&body, None, Some("text/html; charset=no-such-encoding"));

    assert_eq!(encoding, WINDOWS_1252);
}

#[rstest]
#[case::application_xml("application/xml")]
#[case::text_xml("text/xml")]
#[case::xhtml("application/xhtml+xml")]
#[case::suffixed("application/atom+xml")]
#[case::html_without_meta("text/html")]
fn xml_declaration_at_start_selects_encoding(#[case] content_type: &str) {
    let body = with_e_acute(
        "<?xml version=\"1.0\" encoding=\"windows-1252\"?><a>",
        "</a>",
    );

    let encoding = response_encoding(&body, None, Some(content_type));

    assert_eq!(encoding, WINDOWS_1252);
}

#[rstest]
#[case::text_plain(Some("text/plain"))]
#[case::json(Some("application/json"))]
#[case::no_content_type(None)]
fn non_html_non_xml_types_ignore_declarations_and_default_to_utf8(
    #[case] content_type: Option<&str>,
) {
    let body = with_e_acute(
        "<?xml version=\"1.0\" encoding=\"windows-1252\"?><a>",
        "</a>",
    );

    let encoding = response_encoding(&body, None, content_type);

    assert_eq!(encoding, UTF_8);
}

#[test]
fn invalid_utf8_bytes_without_declaration_default_to_utf8() {
    let encoding = response_encoding(&[0x80, 0xE9, 0xFF], None, Some("text/html"));

    assert_eq!(encoding, UTF_8);
}
