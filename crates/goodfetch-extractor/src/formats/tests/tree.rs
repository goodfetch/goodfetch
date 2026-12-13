//! The main-content step on the page's one tree (ADR 0138), through the
//! crate's interface: what a read of the main content and a Page signature
//! count, and the fallback a step that finds nothing answers.

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::FormatsRequest;
use rstest::rstest;
use serde_json::json;

use super::URL;
use crate::{
    Attempts, BuiltIn, Chosen, CleanUp, Context, Document, Extractor, Found, Serialization,
    main_content_length, measured_formats, page_signature,
};

/// A page with a main content.
const PAGE: &str = include_str!("../fixtures/article.html");

/// A Clean-up that removes nothing.
struct Keeps;

impl CleanUp for Keeps {
    fn remove(&self, _document: &ParsedHtml, _url: &str) -> bool {
        false
    }
}

/// A step that finds no main content in any page.
struct FindsNothing;

impl Extractor for FindsNothing {
    fn main_content(&self, _document: ParsedHtml, _url: &str) -> Option<Found> {
        None
    }
}

fn document(html: &str) -> Document<'_> {
    Document {
        html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Served,
    }
}

/// The page's parses, tree copies and runs of the main-content step on
/// `work`.
fn counted(work: &CountedWork) -> (u64, u64, u64) {
    (
        work.read(Row::PageParses),
        work.read(Row::PageTreeCopies),
        work.read(Row::PageReadabilityRuns),
    )
}

/// A read of the main content after the Clean-up rules parses the page
/// once, for the clean-up, whose tree the step then reads, with one run of
/// the step (`F1.readability_runs` ≤ 1). A step that keeps the tree it was
/// handed, dom-smoothie's retries and rs-trafilatura (#1916), copies
/// nothing on a page it finds main content in (#2639).
#[rstest]
#[case::markdown(json!({ "markdown": true }))]
#[case::text(json!({ "text": true }))]
#[case::main_html(json!({ "html": true }))]
fn a_read_of_the_main_content_parses_the_page_once_and_copies_nothing_for_a_step_that_keeps_its_tree(
    #[case] request: serde_json::Value,
    #[values(BuiltIn::DomSmoothie, BuiltIn::Trafilatura)] built_in: BuiltIn,
) {
    let request: FormatsRequest = serde_json::from_value(request).unwrap();
    let work = CountedWork::default();
    let context = Context {
        clean_up: Some(&Keeps),
        extractor: Chosen {
            built_in,
            attempts: Attempts::Retry,
        }
        .extractor(),
        work: work.clone(),
    };

    let measured = measured_formats(&document(PAGE), &request, &context);

    assert!(
        measured
            .main_content_length
            .is_some_and(|length| length > 0)
    );
    assert_eq!(counted(&work), (1, 0, 1));
}

/// A page whose one text is a button's, outside any landmark, which
/// neither built-in keeps as main content.
const BUTTON_PAGE: &str = "<!doctype html><html lang=\"en\"><head><title>Kites</title></head>\
     <body><button>Fly the kite</button></body></html>";

/// A built-in that finds nothing in a page answers the landmarks fallback
/// a step that keeps no tree answers, from the tree it was handed and
/// kept, with no copy of its own (#2639): the fallback's Markdown, text
/// and HTML are those of #1913 (pitfall D02).
#[rstest]
fn a_page_a_built_in_finds_nothing_in_reads_the_fallback_from_the_tree_it_kept(
    #[values(BuiltIn::DomSmoothie, BuiltIn::Trafilatura)] built_in: BuiltIn,
) {
    let request: FormatsRequest = serde_json::from_value(json!({
        "markdown": true,
        "text": true,
        "html": true,
    }))
    .unwrap();
    let read = |extractor: &dyn Extractor| {
        let work = CountedWork::default();
        let context = Context {
            clean_up: Some(&Keeps),
            extractor,
            work: work.clone(),
        };
        let measured = measured_formats(&document(BUTTON_PAGE), &request, &context);
        (measured.formats, counted(&work))
    };

    let extractor = Chosen {
        built_in,
        ..Chosen::default()
    }
    .extractor();
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0138: a test's own parse, on no page's path"
    )]
    let found = extractor.main_content(
        CountedWork::default().parse_html(Row::PageParses, BUTTON_PAGE),
        URL,
    );

    let (kept, kept_counts) = read(extractor);
    let (copied, copied_counts) = read(&FindsNothing);

    assert!(
        found
            .as_ref()
            .is_none_or(|found| found.text.trim().is_empty()),
        "{:?}",
        found.map(|found| found.text)
    );
    assert_eq!(kept, copied);
    assert_eq!(kept.markdown.as_deref(), Some("Fly the kite\n"));
    assert_eq!((kept_counts, copied_counts), ((1, 0, 1), (1, 1, 1)));
}

/// A shadow root, inside the article.
const SHADOW_PAGE: &str = "<html><head><title>Kites</title></head><body><nav><a href=\"/\">Home</a></nav>\
     <article><h1>Bridles</h1><div><template shadowrootmode=\"open\"><p>A bridle sets the angle a \
     kite meets the wind at, and each of its legs is tied to the spar at a point the maker \
     measured.</p><slot></slot></template><p>Shorten the top leg to fly in stronger wind.</p>\
     </div><table><tr><th>Wind</th><td>Leg</td></tr></table><p>Write to \
     <a href=\"mailto:club@kites.test\">the club</a>.</p><ul><li><a href=\"/a\">A</a></li></ul>\
     <img src=\"/kite.png\" alt=\"A kite\"></article><div class=\"ad\">Buy a reel</div>\
     <script type=\"application/ld+json\">{\"@type\": \"Article\"}</script></body></html>";

/// A Clean-up that removes every `div.ad`.
struct RemovesAds;

impl CleanUp for RemovesAds {
    fn remove(&self, document: &ParsedHtml, _url: &str) -> bool {
        let ads = document.select_matcher(
            &CountedWork::default().literal_selector(Row::PageSelectorCompilations, "div.ad"),
        );
        let removed = ads.exists();
        ads.remove();
        removed
    }
}

/// Every format asked of a page the Clean-up rules change, its shadow
/// roots composed, reads one tree of it (`F1.parses` ≤ 1 with every
/// format on, ADR 0138): the clean-up's, composed in place and read by
/// every reader of the cleaned page before the main-content step consumes
/// it, which keeps it for the landmarks fallback, so nothing copies it.
#[rstest]
#[case::rules_keep_the_page(&Keeps as &dyn CleanUp)]
#[case::rules_remove_an_ad(&RemovesAds as &dyn CleanUp)]
fn every_format_asked_reads_one_tree_of_the_page(#[case] clean_up: &dyn CleanUp) {
    let request: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "fit" },
        "html": { "kind": "cleaned" },
        "text": true,
        "links": true,
        "images": true,
        "media": true,
        "tables": true,
        "metadata": true,
        "contacts": true,
    }))
    .unwrap();
    let work = CountedWork::default();
    let context = Context {
        clean_up: Some(clean_up),
        work: work.clone(),
        ..Context::default()
    };

    let measured = measured_formats(&document(SHADOW_PAGE), &request, &context);

    let formats = measured.formats;
    assert!(formats.text.unwrap().contains("A bridle sets the angle"));
    assert_eq!(formats.tables.unwrap().len(), 1);
    assert_eq!(formats.contacts.unwrap().emails.len(), 1);
    assert_eq!(formats.metadata.unwrap().json_ld.len(), 1);
    assert_eq!(formats.images.unwrap().len(), 1);
    assert_eq!(counted(&work), (1, 0, 1));
}

/// A Page signature reads the untouched tree it is given with one run of
/// the step, and no copy: the fallback's text is read before the step
/// consumes the tree.
#[test]
fn a_page_signature_runs_the_step_once_on_one_parse_and_copies_nothing() {
    let work = CountedWork::default();

    let _ = page_signature(&document(PAGE), crate::Chosen::default().extractor(), &work);

    assert_eq!(counted(&work), (1, 0, 1));
}

/// A step that finds no main content in a page holding text outside its
/// landmarks leaves the formats and the Page signature that text, as the
/// formats always read it (pitfall D02): two pages of one title whose text
/// differs sign differently.
#[test]
fn a_page_the_step_finds_nothing_in_is_signed_by_its_text_outside_its_landmarks() {
    let page = |text: &str| {
        format!(
            "<html><head><title>Kites</title></head><body><nav><a href=\"/\">Home</a></nav>\
             <p>{text}</p><footer>Kite club</footer></body></html>"
        )
    };
    let (one, other) = (page("A red kite."), page("A blue kite."));
    let work = CountedWork::default();

    let signed = |html: &str| page_signature(&document(html), &FindsNothing, &work);

    assert_ne!(signed(&one), signed(&other));
    assert_eq!(signed(&one), signed(&page("A   red\nkite.")));
}

/// Lazy HTML serialization in `DomSmoothie` preserves `html.main` (including
/// relative URI fixups), `markdown.main`, `markdown.fit`, `text`, and
/// `main_content` across `Retry` and `SingleAttempt`, as well as non-absolute
/// URLs like `about:blank`, and keeps `main_content_length` at 0 tree copies.
#[rstest]
fn lazy_html_and_text_paths_preserve_formats_relative_uris_and_counts(
    #[values(Attempts::Retry, Attempts::SingleAttempt)] attempts: Attempts,
) {
    let html = include_str!("../fixtures/navigation-and-related.html");
    let request: FormatsRequest = serde_json::from_value(json!({
        "html": { "kind": "main" },
        "markdown": { "content": "main" },
        "text": true,
    }))
    .unwrap();
    let fit_request: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "fit" },
    }))
    .unwrap();
    let extractor = Chosen {
        built_in: BuiltIn::DomSmoothie,
        attempts,
    }
    .extractor();

    let work = CountedWork::default();
    let measured = measured_formats(
        &document(html),
        &request,
        &Context {
            clean_up: None,
            extractor,
            work: work.clone(),
        },
    );
    let main_html = measured.formats.html.as_deref().unwrap();
    assert!(
        main_html.contains("https://kites.test/images/line.jpg"),
        "lazy Article::html() must preserve Readability relative URI fixups: {main_html}"
    );
    assert!(
        measured
            .formats
            .markdown
            .as_deref()
            .unwrap()
            .contains("Braided polyester")
    );
    assert!(
        measured
            .formats
            .text
            .as_deref()
            .unwrap()
            .contains("Braided polyester")
    );
    assert_eq!(
        measured.formats.main_content,
        Some(goodfetch_protocol::page::MainContent::Found)
    );
    let expected_copies = match attempts {
        Attempts::Retry => 0,
        Attempts::SingleAttempt => 1,
    };
    assert_eq!(counted(&work), (1, expected_copies, 1));

    // `markdown.fit` works without eager HTML serialization.
    let fit_measured = measured_formats(
        &document(html),
        &fit_request,
        &Context {
            clean_up: None,
            extractor,
            work: CountedWork::default(),
        },
    );
    assert!(
        fit_measured
            .formats
            .markdown
            .as_deref()
            .unwrap()
            .contains("Braided polyester")
    );

    // Non-absolute URL (`about:blank`) extracts cleanly without failing.
    let about_blank = measured_formats(
        &Document {
            html,
            url: "about:blank",
            base_url: "about:blank",
            serialization: Serialization::Served,
        },
        &request,
        &Context {
            clean_up: None,
            extractor,
            work: CountedWork::default(),
        },
    );
    assert!(
        about_blank
            .formats
            .text
            .as_deref()
            .unwrap()
            .contains("Braided polyester")
    );

    // `main_content_length` uses the text-focused path with 0 tree copies in
    // both Retry and SingleAttempt modes.
    let share_work = CountedWork::default();
    let len = main_content_length(&document(html), extractor, &share_work);
    assert_eq!(Some(len), measured.main_content_length);
    assert_eq!(share_work.read(Row::PageTreeCopies), 0);
    assert_eq!(share_work.read(Row::PageShareReadabilityRuns), 1);
}

/// Vendored `dom_smoothie`'s `*_without_html` paths skip eager HTML
/// serialization while leaving `#readability-page-1` post-processing, relative
/// URI fixups, and `text_content` bit-for-bit identical to `parse()`.
#[test]
fn dom_smoothie_without_html_matches_full_parse_tree_and_text() {
    let html = include_str!("../fixtures/navigation-and-related.html");

    let mut with_html = dom_smoothie::Readability::new(html, Some(URL), None).unwrap();
    let full = with_html.parse().unwrap();

    let mut without_html = dom_smoothie::Readability::new(html, Some(URL), None).unwrap();
    let fast = without_html.parse_without_html().unwrap();
    assert!(fast.content.is_empty());
    assert_eq!(fast.text_content, full.text_content);
    let root_id = CountedWork::default()
        .literal_selector(Row::PageSelectorCompilations, "#readability-page-1");
    assert_eq!(
        without_html.doc.select_single_matcher(&root_id).html(),
        full.content
    );

    let kept = dom_smoothie::Readability::new(html, Some(URL), None)
        .unwrap()
        .parse_keeping_without_html();
    let (kept_article, kept_doc) = kept.parsed.unwrap();
    assert!(kept_article.content.is_empty());
    assert_eq!(kept_article.text_content, full.text_content);
    assert_eq!(
        kept_doc.select_single_matcher(&root_id).html(),
        full.content
    );

    assert!(dom_smoothie::Readability::is_valid_document_url(URL));
    assert!(!dom_smoothie::Readability::is_valid_document_url(
        "about:blank"
    ));
    assert!(!dom_smoothie::Readability::is_valid_document_url(
        "mailto:club@kites.test"
    ));
}
