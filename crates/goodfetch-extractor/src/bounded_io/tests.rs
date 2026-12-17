use std::io::Cursor;

use encoding_rs::WINDOWS_1252;

use super::*;

#[test]
fn read_bounded_accepts_exact_limit_and_rejects_plus_one() {
    let limits = ExpansionLimits {
        max_total_bytes: 100,
        max_member_bytes: 16,
        max_ratio: 0,
        ..ExpansionLimits::default()
    };
    let mut budget = ExpansionBudget::new(limits, 16);

    let exact = vec![b'a'; 16];
    let out = read_bounded(Cursor::new(&exact), 16, &mut budget).expect("exact limit fits");
    assert_eq!(out.len(), 16);
    assert_eq!(budget.bytes_used(), 16);

    let over = vec![b'b'; 17];
    let err = read_bounded(Cursor::new(&over), 16, &mut budget).expect_err("+1 byte fails");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn expansion_ratio_overflow_fails_closed() {
    let limits = ExpansionLimits {
        max_total_bytes: 10_000,
        max_member_bytes: 10_000,
        max_ratio: 10,
        ..ExpansionLimits::default()
    };
    let mut budget = ExpansionBudget::new(limits, 5);
    assert_eq!(budget.effective_total_limit(), 50);

    let ok =
        read_bounded(Cursor::new(vec![b'x'; 50]), 100, &mut budget).expect("exact 10x ratio fits");
    assert_eq!(ok.len(), 50);

    let err = read_bounded(Cursor::new(b"z"), 100, &mut budget).expect_err("+1 breaks ratio");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn entry_count_and_nesting_depth_limits_enforce_and_unwind() {
    let limits = ExpansionLimits {
        max_entries: 2,
        max_depth: 2,
        ..ExpansionLimits::default()
    };
    let mut budget = ExpansionBudget::new(limits, 64);

    budget.reserve_entry().expect("entry 1");
    budget.reserve_entry().expect("entry 2");
    let err = budget.reserve_entry().expect_err("entry 3 exceeds limit");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    {
        let mut g1 = budget.enter_depth().expect("depth 1");
        assert_eq!(g1.depth(), 1);
        {
            let mut g2 = g1.enter_depth().expect("depth 2");
            assert_eq!(g2.depth(), 2);
            let err = g2.enter_depth().expect_err("depth 3 exceeds limit");
            assert!(matches!(
                err,
                ConvertError::Invalid {
                    reason: ConvertInvalidReason::LimitExceeded,
                    ..
                }
            ));
        }
        assert_eq!(g1.depth(), 1);
    }
    assert_eq!(budget.depth(), 0);
}

#[test]
fn sanitize_archive_path_rejects_traversal_and_normalizes_safe_paths() {
    assert_eq!(
        sanitize_archive_path("./word/document.xml").expect("relative path"),
        "word/document.xml"
    );
    assert_eq!(
        sanitize_archive_path("word\\document.xml").expect("windows sep"),
        "word/document.xml"
    );
    assert_eq!(
        sanitize_archive_path("a/..hidden/file.txt").expect("dot-prefixed name"),
        "a/..hidden/file.txt"
    );

    for bad in [
        "",
        ".",
        "./",
        "/etc/passwd",
        "\\etc\\passwd",
        "\\\\server\\share\\x",
        "../secret",
        "a/b/../../secret",
        "..\\secret",
        "a\\..\\b",
        "C:foo.txt",
        "C:\\Windows\\win.ini",
        "d:/secret.txt",
        "good\0evil.txt",
    ] {
        let err = sanitize_archive_path(bad).expect_err(bad);
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }
}

#[test]
fn reject_xml_dtd_or_entity_catches_xxe_and_allows_cdata() {
    reject_xml_dtd_or_entity(b"<root><item>hello</item></root>").expect("plain XML");
    reject_xml_dtd_or_entity(b"<feed><content><![CDATA[<!DOCTYPE html>]]></content></feed>")
        .expect("CDATA literal allowed");
    reject_xml_dtd_or_entity(b"<!-- <!DOCTYPE note> --><root/>").expect("comment literal allowed");

    for bad in [
        b"<!DOCTYPE foo SYSTEM \"http://evil/\"><foo/>".as_slice(),
        b"<?xml version=\"1.0\"?><!doctype html>".as_slice(),
        b"<!ENTITY xxe SYSTEM \"file:///etc/passwd\">".as_slice(),
        b"<!ENTITY % pe SYSTEM \"http://evil/dtd\">".as_slice(),
    ] {
        let err = reject_xml_dtd_or_entity(bad).expect_err("DTD/ENTITY rejected");
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }

    let mut utf16_le = vec![0xFF, 0xFE];
    for b in b"<!DOCTYPE x>" {
        utf16_le.push(*b);
        utf16_le.push(0);
    }
    assert!(reject_xml_dtd_or_entity(&utf16_le).is_err());
}

#[test]
fn checked_capacity_caps_untrusted_lengths() {
    assert_eq!(checked_capacity(0, 1024), 0);
    assert_eq!(checked_capacity(512, 1024), 512);
    assert_eq!(checked_capacity(usize::MAX, 1024), 1024);
}

#[test]
fn decode_text_bytes_delegates_to_resolve_encoding_without_guessing() {
    let utf8 = decode_text_bytes("café".as_bytes(), None, None).expect("valid UTF-8");
    assert_eq!(utf8.text, "café");
    assert_eq!(utf8.encoding_source(), ConvertEncodingSource::Utf8);

    let latin_bytes = [0x63, 0x61, 0x66, 0xE9];
    assert!(matches!(
        decode_text_bytes(&latin_bytes, None, None),
        Err(ConvertError::EncodingUnresolved { .. })
    ));

    let forced = decode_text_bytes(&latin_bytes, Some(WINDOWS_1252), None).expect("forced wins");
    assert_eq!(forced.text, "café");
    assert_eq!(forced.encoding_source(), ConvertEncodingSource::Forced);

    let header = decode_text_bytes(&latin_bytes, None, Some("windows-1252")).expect("charset wins");
    assert_eq!(header.text, "café");
    assert_eq!(header.encoding_source(), ConvertEncodingSource::Header);
}
