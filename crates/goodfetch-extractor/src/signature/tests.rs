//! `page_signature` through the crate's interface: two documents match
//! when their titles and the text of their main content match, white space
//! aside, whatever else differs; no owned code is mocked (ADR 0062).

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use rstest::rstest;
use sha2::{Digest as _, Sha256};

use crate::{Attempts, BuiltIn, Chosen, Document, Extractor, Found, Serialization, page_signature};

const URL: &str = "https://kites.test/events/2026/10";

fn page(title: &str, main: &str, nav: &str) -> String {
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body>\
         <nav>{nav}</nav><main><article><h1>Events</h1><p>{main}</p>\
         <p>Every kite meeting of the club is listed here, with its field and its time, \
         so that members can plan a weekend of flying together.</p></article></main>\
         <footer>Kite club</footer></body></html>"
    )
}

fn signature(html: &str, url: &str) -> [u8; 32] {
    page_signature(
        &Document {
            html,
            url,
            base_url: url,
            serialization: Serialization::Served,
        },
        Chosen::default().extractor(),
        &goodfetch_counted_work::CountedWork::default(),
    )
}

/// The same title and main text match, though the navigation, the links,
/// the white space and the URL differ.
#[rstest]
#[case::navigation(
    page("Events", "No events this month.", "<a href=\"/2026/09\">Previous</a>"),
    page(
        "Events",
        "No events this month.",
        "<a href=\"/2026/11\">Next</a> <a href=\"/\">Home</a>"
    )
)]
#[case::white_space(
    page("Events", "No events this month.", ""),
    page("  Events\n", "No   events\n\tthis month.", "")
)]
#[case::links_in_the_text(
    page("Events", "No events this <a href=\"/a?ref=1\">month</a>.", ""),
    page("Events", "No events this <a href=\"/a?ref=2\">month</a>.", "")
)]
fn pages_that_read_the_same_match(#[case] one: String, #[case] other: String) {
    assert_eq!(
        signature(&one, URL),
        signature(&other, "https://kites.test/events/2026/11")
    );
}

/// A title or a main text that differs makes another signature, and so
/// does text moved from the title into the main content. A title keeps a
/// no-break space, as `metadata.title` does (the HTML Standard collapses a
/// title's ASCII white space alone).
#[rstest]
#[case::title(
    page("Events", "No events this month.", ""),
    page("Events, October", "No events this month.", "")
)]
#[case::main_text(
    page("Events", "No events this month.", ""),
    page("Events", "One event this month.", "")
)]
#[case::text_moved(
    page("Events A", "No events this month.", ""),
    page("Events", "A No events this month.", "")
)]
#[case::a_no_break_space_in_the_title(
    page("Kite\u{a0}events", "No events this month.", ""),
    page("Kite events", "No events this month.", "")
)]
fn pages_that_read_differently_differ(#[case] one: String, #[case] other: String) {
    assert_ne!(signature(&one, URL), signature(&other, URL));
}

/// A document with no main content is signed by its title alone, so two
/// navigation-only pages of one title match.
#[test]
fn a_page_with_no_main_content_is_signed_by_its_title() {
    let navigation = |links: &str| {
        format!("<html><head><title>Menu</title></head><body><nav>{links}</nav></body></html>")
    };
    let one = signature(&navigation("<a href=\"/a\">A</a>"), URL);
    let other = signature(&navigation("<a href=\"/b\">B</a>"), URL);
    let titled = signature(
        "<html><head><title>Other</title></head><body><nav></nav></body></html>",
        URL,
    );
    assert_eq!(one, other);
    assert_ne!(one, titled);
    let expected: [u8; 32] = Sha256::digest(b"Menu\0").into();
    assert_eq!(one, expected);
}

/// Independent reference SHA-256 of `<title>\0<main_text>` proves bit-identical
/// signatures for Unicode whitespace collapsing in main text, ASCII-only
/// whitespace collapsing in title (preserving U+00A0), landmark fallback across
/// both `Retry` and `SingleAttempt`, and non-absolute URLs such as `about:blank`.
#[test]
fn page_signature_matches_sha256_reference_across_whitespace_fallback_and_non_absolute_urls() {
    let sha = |expected: &str| -> [u8; 32] { Sha256::digest(expected.as_bytes()).into() };

    // Unicode whitespace (NBSP, em-space, newline, tab) collapses in main text
    // while NBSP in title is preserved.
    let unicode_html = "<!doctype html><html><head><title>  Kite\u{a0}club \n </title></head>\
        <body><main><article><p>Alpha\u{a0}beta\u{2003}\tgamma\n\ndelta.</p> \
        <p>Every kite meeting of the club is listed here, with its field and its time, \
        so that members can plan a weekend of flying together.</p></article></main></body></html>";
    let expected_body = "Alpha beta gamma delta. Every kite meeting of the club is listed here, \
        with its field and its time, so that members can plan a weekend of flying together.";
    assert_eq!(
        signature(unicode_html, URL),
        sha(&format!("Kite\u{a0}club\0{expected_body}"))
    );
    // Non-absolute URLs such as `about:blank` fall back cleanly to no base URL.
    assert_eq!(
        signature(unicode_html, "about:blank"),
        signature(unicode_html, URL)
    );
    assert_eq!(
        signature(unicode_html, "mailto:club@kites.test"),
        signature(unicode_html, URL)
    );

    // Landmark fallback: Readability finds nothing in a lone button, so both
    // Retry and SingleAttempt fall back to text outside landmarks with 0 tree copies.
    let button_html = "<!doctype html><html><head><title>Kites</title></head>\
        <body><button>  Fly\u{a0}the\tkite  </button></body></html>";
    for attempts in [Attempts::Retry, Attempts::SingleAttempt] {
        let work = CountedWork::default();
        let extractor = Chosen {
            built_in: BuiltIn::DomSmoothie,
            attempts,
        }
        .extractor();
        let digest = page_signature(
            &Document {
                html: button_html,
                url: URL,
                base_url: URL,
                serialization: Serialization::Served,
            },
            extractor,
            &work,
        );
        assert_eq!(digest, sha("Kites\0Fly the kite"));
        assert_eq!(work.read(Row::PageTreeCopies), 0);
        assert_eq!(work.read(Row::PageReadabilityRuns), 1);
    }
}

/// `page_signature` uses `Extractor::main_text` when an implementation provides
/// a text-focused override, while custom implementations that only implement
/// `main_content` keep working via the defaulted method.
#[test]
fn page_signature_uses_text_focused_extractor_path_when_provided() {
    struct TextOnly;

    impl Extractor for TextOnly {
        fn main_content(&self, _document: ParsedHtml, _url: &str) -> Option<Found> {
            panic!("page_signature must use Extractor::main_text when available");
        }

        fn main_text(&self, _document: ParsedHtml, _url: &str) -> Option<String> {
            Some("  Focused\u{a0}text  ".to_owned())
        }
    }

    let digest = page_signature(
        &Document {
            html: "<html><head><title>Title</title></head><body><p>Body</p></body></html>",
            url: URL,
            base_url: URL,
            serialization: Serialization::Served,
        },
        &TextOnly,
        &CountedWork::default(),
    );
    let expected: [u8; 32] = Sha256::digest(b"Title\0Focused text").into();
    assert_eq!(digest, expected);
}
