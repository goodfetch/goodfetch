//! The fetch tiers' benchmark scenarios (ADR 0071), shared by the Callgrind
//! and DHAT targets: the decoding order of ADR 0119 over a pinned corpus of
//! documents, each found its encoding and decoded as a non-browser tier
//! reads a crawl request's document, with no network, no sleep and no
//! timing.

use goodfetch_encoding::{Kind, content_type};
use goodfetch_fetch_tier::bench_api::decode_document;
use goodfetch_fetch_tier::sniff;

/// `line` repeated past the first 1,024 bytes of a document.
fn past_1024(line: &str) -> String {
    line.repeat(1024 / line.len() + 2)
}

/// A document of about 8 KiB: `head` in its head, then paragraphs of
/// `text`, written in `encoding`.
fn document(head: &str, text: &str, encoding: &'static encoding_rs::Encoding) -> Vec<u8> {
    let body = format!("<p>{text}</p>\n").repeat(8192 / (text.len() + 8));
    let html = format!(
        "<!doctype html>\n<html><head>{head}<title>Bench</title></head>\n<body><main>{body}</main></body></html>\n"
    );
    encoding.encode(&html).0.into_owned()
}

/// The corpus: each document with its `Content-Type`, one per step of the
/// order and the guess that escalates.
pub(crate) fn corpus() -> Vec<(Vec<u8>, Option<&'static str>)> {
    let japanese = "東京は日本の首都です。今日はいい天気ですね。";
    let russian = "Москва — столица России.";
    let mut bom = b"\xEF\xBB\xBF".to_vec();
    bom.extend(document("", japanese, encoding_rs::UTF_8));
    vec![
        (bom, Some("text/html")),
        (
            document("", japanese, encoding_rs::SHIFT_JIS),
            Some("text/html; charset=Shift_JIS"),
        ),
        (
            document(
                "<meta charset=\"windows-1251\">",
                russian,
                encoding_rs::WINDOWS_1251,
            ),
            Some("text/html"),
        ),
        (
            document(
                &format!(
                    "{}<meta charset=\"windows-1251\">",
                    past_1024("<meta name=\"keywords\" content=\"bench\">")
                ),
                russian,
                encoding_rs::WINDOWS_1251,
            ),
            Some("text/html"),
        ),
        (
            document("", japanese, encoding_rs::UTF_8),
            Some("text/html"),
        ),
        (document("", japanese, encoding_rs::UTF_8), None),
        (
            document("", japanese, encoding_rs::SHIFT_JIS),
            Some("text/html"),
        ),
    ]
}

/// Finds each document's encoding and decodes it as a non-browser tier
/// does, a response with no `Content-Type` typed by sniffing; answers the
/// characters decoded and how many documents only a guess reads.
pub(crate) fn decode_all(corpus: &[(Vec<u8>, Option<&'static str>)]) -> (usize, usize) {
    let mut characters = 0;
    let mut guesses = 0;
    for (body, header) in corpus {
        let (essence, charset) =
            header.map_or_else(|| (sniff(body, "/").to_owned(), None), content_type);
        match decode_document(body, Kind::of(&essence), charset, None) {
            Some(text) => characters += text.chars().count(),
            None => guesses += 1,
        }
    }
    (characters, guesses)
}
