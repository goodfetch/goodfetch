//! Deterministic benchmark scenarios for `goodfetch-encoding` (ADR 0071):
//! `Content-Type` header parsing and Chrome-compatible HTML/XML encoding
//! declaration prescanning.

use goodfetch_encoding::{Kind, content_type, declared};

const HEADERS: [&str; 8] = [
    "text/html; charset=utf-8",
    "text/html; charset=\"ISO-8859-1\"",
    "application/xhtml+xml; charset=windows-1252; boundary=abc",
    "application/json; charset=UTF-8",
    "TEXT/PLAIN; CHARSET=shift_jis",
    "text/xml; version=1.0; charset=euc-jp",
    "application/octet-stream",
    "text/html; foo=\"bar; charset=fake\"; charset=utf-8",
];

const HTML_BODIES: [&[u8]; 4] = [
    b"<!doctype html><html><head><meta charset=\"utf-8\"><title>Bench</title></head><body>Hello</body></html>",
    b"<html><head><!-- comment with <meta charset=latin1> --><meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1252\"></head></html>",
    b"\xEF\xBB\xBF<!doctype html><html><head><title>BOM</title></head><body>UTF-8 BOM</body></html>",
    b"<!doctype html><html><head><link rel=\"stylesheet\" href=\"/a.css\"><meta name=\"viewport\" content=\"width=device-width\"><meta charset='iso-8859-1'></head></html>",
];

const XML_BODIES: [&[u8]; 3] = [
    b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><feed><entry>ok</entry></feed>",
    b"<?xml version='1.0' encoding='ISO-8859-1'?><root/>",
    b"<root><item>no xml decl</item></root>",
];

pub(crate) fn parse_content_types(repeats: usize) -> usize {
    let mut matched = 0usize;
    for idx in 0..repeats {
        let header = HEADERS[idx % HEADERS.len()];
        let (essence, charset) = content_type(header);
        matched += essence.len() + charset.map_or(0, str::len);
    }
    assert!(matched > 0, "content_type must parse non-empty essences");
    matched
}

pub(crate) fn prescan_documents(repeats: usize) -> usize {
    let mut detected = 0usize;
    for idx in 0..repeats {
        let html = HTML_BODIES[idx % HTML_BODIES.len()];
        if let Some(enc) = declared(html, Kind::Html) {
            detected += enc.name().len();
        }
        let xml = XML_BODIES[idx % XML_BODIES.len()];
        if let Some(enc) = declared(xml, Kind::Xml) {
            detected += enc.name().len();
        }
    }
    assert!(detected > 0, "declared must detect HTML and XML encodings");
    detected
}
