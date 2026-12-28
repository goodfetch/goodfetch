//! A response's body decoded from its Engine-resolved canonical WHATWG
//! Encoding name and parsed as JSON (ADR 0119): `decode` strips a matching
//! BOM, honours legacy and special WHATWG encodings, replaces invalid bytes
//! with U+FFFD, and falls back defensively to UTF-8 on an unknown name;
//! `json` decodes UTF-8 and ignores a leading BOM.
//! Covers: `story:11-85`

use goodfetch_protocol::error_code::ErrorCode;
use rstest::rstest;
use serde_json::{Value, json};

use super::decoding::{decode, json};

/// The URL of the response a JSON test reads.
const URL: &str = "https://shop.test/data.json";

/// 日本語 in `Shift_JIS`.
const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

#[rstest]
#[case::utf8_bom(b"\xEF\xBB\xBFcaf\xC3\xA9".as_slice(), "UTF-8", "café")]
#[case::utf16le_bom(b"\xFF\xFEa\x00\xE9\x00".as_slice(), "UTF-16LE", "aé")]
#[case::utf16be_bom(b"\xFE\xFF\x00a\x00\xE9".as_slice(), "UTF-16BE", "aé")]
fn decode_strips_matching_bom(#[case] body: &[u8], #[case] encoding: &str, #[case] expected: &str) {
    assert_eq!(decode(body, encoding), expected);
}

#[rstest]
#[case::shift_jis(&SHIFT_JIS, "Shift_JIS", "日本語")]
#[case::windows_1252_with_c1_euro(&[0x80, b' ', 0xE9], "windows-1252", "€ é")]
#[case::koi8_u(&[0xA4, 0xA6, 0xA7, 0xAD], "KOI8-U", "єіїґ")]
#[case::windows_1255(&[0xCA], "windows-1255", "\u{05BA}")]
#[case::replacement_non_empty(b"anything", "replacement", "\u{FFFD}")]
#[case::replacement_empty(b"", "replacement", "")]
#[case::x_user_defined(&[b'A', 0x80, 0xFF], "x-user-defined", "A\u{F780}\u{F7FF}")]
fn decode_honours_canonical_whatwg_encodings(
    #[case] body: &[u8],
    #[case] encoding: &str,
    #[case] expected: &str,
) {
    assert_eq!(decode(body, encoding), expected);
}

#[test]
fn decode_replaces_invalid_bytes_with_replacement_character() {
    assert_eq!(decode(&[b'a', 0xFF, b'b'], "UTF-8"), "a\u{FFFD}b");
}

#[test]
fn decode_falls_back_defensively_to_utf8_when_encoding_name_is_unknown() {
    let body = [b"\xEF\xBB\xBF".as_slice(), "café".as_bytes(), &[0xFF]].concat();

    assert_eq!(decode(&body, "no-such-encoding"), "café\u{FFFD}");
}

#[test]
fn json_ignores_a_leading_bom_and_decodes_utf_8_whatever_the_charset() {
    let body = [b"\xEF\xBB\xBF".as_slice(), "{\"name\":\"café\"}".as_bytes()].concat();

    let parsed: Value = json(&body, URL.to_owned()).unwrap();

    assert_eq!(parsed, json!({ "name": "café" }));
}

/// Covers: `error:response_not_json`
#[test]
fn json_of_a_body_that_is_no_json_fails_with_response_not_json_naming_its_url() {
    let refused = json::<Value>(b"<html></html>", URL.to_owned()).unwrap_err();

    assert_eq!(
        (refused.code(), refused.url()),
        (ErrorCode::RESPONSE_NOT_JSON, Some(URL))
    );
}
