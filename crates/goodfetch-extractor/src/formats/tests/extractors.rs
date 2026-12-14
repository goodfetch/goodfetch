//! The main-content step `content.extractor` chooses (#788): each
//! built-in by its name, the main content each finds where they differ,
//! and the rules the composition holds every step to, whichever it is.
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a test's own parse, on no page's path"
)]

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::page::{FormatsRequest, MainContent, PageFormats};
use rstest::rstest;
use serde_json::json;

use super::URL;
use crate::{Attempts, BuiltIn, Chosen, Context, Document, Serialization, formats};

/// `built_in` with the default attempts.
fn chosen(built_in: BuiltIn) -> Chosen {
    Chosen {
        built_in,
        ..Chosen::default()
    }
}

/// The Markdown and the text the `chosen` step reads from `html` at
/// [`URL`].
fn read_with(html: &str, chosen: Chosen) -> PageFormats {
    let request: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "text": true })).unwrap();
    formats(
        &Document {
            html,
            url: URL,
            base_url: URL,
            serialization: Serialization::Served,
        },
        &request,
        &Context {
            clean_up: None,
            extractor: chosen.extractor(),
            work: goodfetch_counted_work::CountedWork::default(),
        },
    )
}

/// Covers: `story:6-11`
#[test]
fn each_built_in_is_chosen_by_its_name_and_dom_smoothie_by_default() {
    assert_eq!(BuiltIn::named("dom_smoothie"), Some(BuiltIn::DomSmoothie));
    assert_eq!(BuiltIn::named("trafilatura"), Some(BuiltIn::Trafilatura));
    assert_eq!(BuiltIn::named("readability"), None);
    assert_eq!(BuiltIn::default(), BuiltIn::DomSmoothie);
}

/// Covers: `story:6-11`
#[test]
fn the_two_built_ins_find_another_main_content_on_one_article() {
    let html = include_str!("../fixtures/navigation-and-related.html");

    let dom_smoothie = read_with(html, chosen(BuiltIn::DomSmoothie));
    let trafilatura = read_with(html, chosen(BuiltIn::Trafilatura));

    let image = "![](https://kites.test/images/line.jpg)";
    let paragraph = "Braided polyester is the usual choice for single-line kites";
    for read in [&dom_smoothie, &trafilatura] {
        assert_eq!(read.main_content, Some(MainContent::Found));
        assert!(read.markdown.as_deref().unwrap().contains(paragraph));
        assert!(read.text.as_deref().unwrap().contains(paragraph));
    }
    assert!(
        dom_smoothie.markdown.as_deref().unwrap().contains(image),
        "{dom_smoothie:?}"
    );
    assert!(
        !trafilatura.markdown.as_deref().unwrap().contains(image),
        "{trafilatura:?}"
    );
}

/// A step that finds no text where the document holds some, as
/// rs-trafilatura on a list of links alone, answers what the document
/// holds outside its navigation landmarks, never `none` (pitfall D02).
///
/// Covers: `story:6-11`
#[rstest]
fn a_document_with_text_outside_its_landmarks_has_main_content_whatever_the_step(
    #[values(BuiltIn::DomSmoothie, BuiltIn::Trafilatura)] built_in: BuiltIn,
) {
    let html = r#"<!doctype html><html lang="en"><head><title>Links</title></head><body>
<ul><li><a href="https://example.test/one">One</a></li><li><a href="https://example.test/two">Two</a></li></ul>
</body></html>"#;

    let read = read_with(html, chosen(built_in));

    assert_eq!(read.main_content, Some(MainContent::Found));
    let markdown = read.markdown.unwrap();
    assert!(
        markdown.contains("[One](https://example.test/one)")
            && markdown.contains("[Two](https://example.test/two)"),
        "{markdown:?}"
    );
}

/// Covers: `story:6-11`, `story:6-12`
#[rstest]
fn a_document_with_no_main_content_answers_none_whatever_the_step(
    #[values(BuiltIn::DomSmoothie, BuiltIn::Trafilatura)] built_in: BuiltIn,
) {
    let read = read_with(
        include_str!("../fixtures/no-main-content.html"),
        chosen(built_in),
    );

    assert_eq!(read.main_content, Some(MainContent::None));
    assert_eq!(read.markdown.as_deref(), Some(""));
    assert_eq!(read.text.as_deref(), Some(""));
}

/// rs-trafilatura reads the tree it is given, never a parse of that tree's
/// serialization (#1916): a script whose text, set on the tree, closes the
/// script and opens a paragraph is a script on the tree, and a paragraph
/// only once the serialization is parsed again.
///
/// Covers: `story:6-11`
#[test]
fn trafilatura_reads_the_tree_it_is_given_never_a_parse_of_its_serialization() {
    let html = r#"<!doctype html><html lang="en"><head><title>Bridles</title></head><body>
<article><h1>Bridles</h1>
<p>A two-leg bridle sets the angle a single-line kite meets the wind at, and moving its towing point a centimetre changes how the kite climbs.</p>
<script></script>
<p>Tie the towing point with a lark's head knot, so it slides when you want it to and holds when the line is under load.</p>
</article></body></html>"#;
    let work = CountedWork::default();
    let tree = work.parse_html(Row::PageParses, html);
    let script = work
        .compile_selector(Row::PageSelectorCompilations, "script")
        .unwrap();
    tree.select_matcher(&script).set_text(
        "</script><p>A paragraph that only a parse of the tree's serialization holds, long enough to read as content.</p><script>",
    );

    let found = chosen(BuiltIn::Trafilatura)
        .extractor()
        .main_content(tree, URL)
        .unwrap();

    assert!(found.text.contains("lark's head knot"), "{found:?}");
    assert!(!found.text.contains("only a parse"), "{found:?}");
}

/// Covers: `setting:extraction.readability`
#[test]
fn each_number_of_attempts_is_chosen_by_its_name_and_retry_by_default() {
    assert_eq!(Attempts::named("retry"), Some(Attempts::Retry));
    assert_eq!(
        Attempts::named("single_attempt"),
        Some(Attempts::SingleAttempt)
    );
    assert_eq!(Attempts::named("once"), None);
    assert_eq!(
        Chosen::default(),
        Chosen {
            built_in: BuiltIn::DomSmoothie,
            attempts: Attempts::Retry,
        }
    );
}

/// A short page whose text sits in a block a first attempt drops as
/// unlikely content: one longer than its other text.
const SHORT_PAGE: &str = r#"<!doctype html><html lang="en"><head><title>Knots</title></head><body>
<div class="comment"><p>A lark's head knot holds a bridle to the towing ring, and a figure-eight loop at the end of the flying line keeps it from slipping under load.</p>
<p>Tie both before the first launch of the day, and check them again after a hard landing, since a knot that has worked loose shows it only when the line pulls.</p></div>
<div><p>Questions go to the club.</p></div>
</body></html>"#;

/// `retry` tries `dom_smoothie` again while it finds under 500 characters
/// and keeps the best it found; `single_attempt` keeps what its one
/// attempt, the first `retry` makes, finds.
///
/// Covers: `setting:extraction.readability`
#[test]
fn a_retry_keeps_text_a_single_attempt_drops_on_a_short_page() {
    let retry = read_with(SHORT_PAGE, chosen(BuiltIn::DomSmoothie));
    let single = read_with(
        SHORT_PAGE,
        Chosen {
            built_in: BuiltIn::DomSmoothie,
            attempts: Attempts::SingleAttempt,
        },
    );

    let knot = "lark's head knot";
    assert!(retry.text.as_deref().unwrap().contains(knot), "{retry:?}");
    assert!(
        !single.text.as_deref().unwrap().contains(knot),
        "{single:?}"
    );
}

/// rs-trafilatura tries once whatever `extraction.readability` says.
///
/// Covers: `setting:extraction.readability`
#[test]
fn trafilatura_reads_the_same_whatever_the_attempts() {
    let html = include_str!("../fixtures/navigation-and-related.html");
    let read = |attempts| {
        read_with(
            html,
            Chosen {
                built_in: BuiltIn::Trafilatura,
                attempts,
            },
        )
    };

    assert_eq!(read(Attempts::SingleAttempt), read(Attempts::Retry));
}

/// The Page signature reads the main text the formats read when both run
/// the same step on a page no Clean-up rule changes, under each value of
/// `extraction.readability`, white space aside.
///
/// Covers: `setting:extraction.readability`
#[rstest]
fn the_page_signature_reads_the_main_text_the_formats_read_with_one_step(
    #[values(BuiltIn::DomSmoothie, BuiltIn::Trafilatura)] built_in: BuiltIn,
    #[values(Attempts::Retry, Attempts::SingleAttempt)] attempts: Attempts,
    #[values(
        SHORT_PAGE,
        include_str!("../fixtures/navigation-and-related.html"),
        include_str!("../fixtures/article.html")
    )]
    html: &str,
) {
    let chosen = Chosen { built_in, attempts };
    let work = CountedWork::default();

    let (_, signed) = crate::main_content::title_and_main_text_of(
        work.parse_html(Row::PageParses, html),
        URL,
        chosen.extractor(),
        &work,
    );
    let formats = read_with(html, chosen);

    // The formats' text puts a break between blocks the signature's runs
    // together.
    let unspaced = |text: &str| text.split_whitespace().collect::<String>();
    assert_eq!(
        unspaced(&signed),
        unspaced(formats.text.as_deref().unwrap())
    );
}

/// Deeply nested HTML (10,000+ nested `<div>` elements) parses and runs
/// main-content, text, HTML, and Markdown extraction in bounded time without
/// losing the page's text (#3614).
///
/// Covers: `story:6-11`
#[rstest]
fn deeply_nested_html_extracts_main_content_text_and_markdown_in_bounded_time(
    #[values(BuiltIn::DomSmoothie, BuiltIn::Trafilatura)] built_in: BuiltIn,
) {
    let depth = 10_000;
    let paragraph = "A deeply nested page still delivers its main content in bounded time.";
    let html = format!(
        "<!doctype html><html><head><title>Deep</title></head><body>{}<article><p>{paragraph}</p></article>{}</body></html>",
        "<div>".repeat(depth),
        "</div>".repeat(depth),
    );
    let request: FormatsRequest = serde_json::from_value(json!({
        "html": true,
        "text": true,
        "markdown": true
    }))
    .unwrap();
    let read = formats(
        &Document {
            html: &html,
            url: URL,
            base_url: URL,
            serialization: Serialization::Served,
        },
        &request,
        &Context {
            clean_up: None,
            extractor: chosen(built_in).extractor(),
            work: CountedWork::default(),
        },
    );

    assert_eq!(read.main_content, Some(MainContent::Found));
    assert!(
        read.text.as_deref().unwrap().contains(paragraph),
        "{read:?}"
    );
    assert!(
        read.markdown.as_deref().unwrap().contains(paragraph),
        "{read:?}"
    );
    assert!(
        read.html.as_deref().unwrap().contains(paragraph),
        "{read:?}"
    );
}

const BOUNDED_SHAPE_PARAGRAPH: &str =
    "A wide nested page still delivers its main content in bounded time.";

fn wide_siblings_html() -> String {
    use std::fmt::Write as _;

    let open_64 = "<div>".repeat(64);
    let close_64 = "</div>".repeat(64);
    let mut wide_children = String::new();
    for i in 0..120 {
        let _ = write!(
            wide_children,
            "<div style=\"color:red\"><p>Section {i}: {BOUNDED_SHAPE_PARAGRAPH}</p></div>"
        );
    }
    format!(
        "<!doctype html><html><head><title>Wide</title></head><body>{open_64}{wide_children}{close_64}</body></html>"
    )
}

fn sibling_towers_html() -> String {
    use std::fmt::Write as _;

    let open_64 = "<div>".repeat(64);
    let close_64 = "</div>".repeat(64);
    let mut towers = String::new();
    for i in 0..64 {
        let _ = write!(
            towers,
            "{open_64}<p>Tower {i}: {BOUNDED_SHAPE_PARAGRAPH}</p>{close_64}"
        );
    }
    format!("<!doctype html><html><head><title>Towers</title></head><body>{towers}</body></html>")
}

fn nested_containers_html() -> String {
    format!(
        "<!doctype html><html><head><title>Containers</title></head><body>\
         {}<li><p>{BOUNDED_SHAPE_PARAGRAPH}</p></li>{}\
         {}<p>table text</p>{}\
         {}<p>kept text</p>{}\
         <article><p>{}<span>{BOUNDED_SHAPE_PARAGRAPH}</span>{}</p></article>\
         </body></html>",
        "<ul>".repeat(128),
        "</ul>".repeat(128),
        "<table><tr><td>".repeat(64),
        "</td></tr></table>".repeat(64),
        "<form><fieldset>".repeat(64),
        "</fieldset></form>".repeat(64),
        "<del>".repeat(128),
        "</del>".repeat(128),
    )
}

fn nested_objects_html() -> String {
    format!(
        "<!doctype html><html><head><title>Objects</title></head><body>\
         <article><p>{BOUNDED_SHAPE_PARAGRAPH}</p>\
         {}<span>fallback</span>{}\
         </article></body></html>",
        "<object>".repeat(128),
        "</object>".repeat(128),
    )
}

/// Wide-sibling nested HTML (`64×N`) and nested `<ul>`/`<table>`/`<form>`/`<del>`/`<object>`
/// structures stay linear in `dom_smoothie`'s bottom-up `clean_conditionally`
/// and iterative `clean_styles` / `is_phrasing_content` passes.
///
/// Covers: `story:6-11`
#[rstest]
#[case::wide_siblings(wide_siblings_html())]
#[case::sibling_towers(sibling_towers_html())]
#[case::nested_containers(nested_containers_html())]
#[case::nested_objects(nested_objects_html())]
fn wide_sibling_and_nested_container_shapes_extract_in_bounded_time(#[case] html: String) {
    let request: FormatsRequest = serde_json::from_value(json!({
        "html": true,
        "text": true,
        "markdown": { "content": "fit" }
    }))
    .unwrap();

    let read = formats(
        &Document {
            html: &html,
            url: URL,
            base_url: URL,
            serialization: Serialization::Served,
        },
        &request,
        &Context::default(),
    );
    assert!(
        read.text
            .as_deref()
            .unwrap_or_default()
            .contains(BOUNDED_SHAPE_PARAGRAPH),
        "{read:?}"
    );
}

/// Bottom-up `clean_conditionally` preserves readability cleaning semantics:
/// split loading words are removed, trailing dots on non-loading words do not
/// trigger `AD_WORDS`, data tables and video embeds survive, link-dense blocks
/// are dropped, and `clean_styles` strips presentational attributes while
/// leaving `<svg>` untouched.
///
/// Covers: `story:6-11`
#[test]
fn clean_conditionally_and_clean_styles_preserve_readability_semantics() {
    let html = r#"<!doctype html>
<html>
<head><title>Article Title</title></head>
<body>
<article>
  <p style="font-size:14px">First long paragraph of the main article, with enough prose and commas, to clearly establish the primary body content of this page for readability scoring and exceed the character threshold on the strict pass.</p>
  <p style="margin:8px">Second long paragraph of the main article, also containing plenty of normal words and punctuation, so the article container is unambiguously selected as the top candidate without triggering fallback retries.</p>
  <p style="padding:4px">Third long paragraph of the main article, bringing the total body length well past five hundred characters so that clean_conditionally runs and its result is kept directly by the first strict readability pass.</p>
  <div id="split-loading"><div><span>Loa</span><span>ding...</span></div></div>
  <div id="ad-with-dot"><p>ad.</p><p></p></div>
  <div id="link-junk"><div><a href="/a">one</a> <a href="/b">two</a> <a href="/c">three</a></div></div>
  <div id="table-wrap"><a href="/x">x</a> <a href="/y">y</a><table><thead><tr><th>Metric</th><th>Value</th></tr></thead><tbody><tr><td>Latency</td><td><div><a href="/ms">42ms</a></div></td></tr></tbody></table></div>
  <div id="video-wrap"><iframe src="https://www.youtube.com/embed/abc123"></iframe><p>Video caption text.</p></div>
  <div id="object-video-wrap"><object><param name="movie" value="https://www.youtube.com/embed/obj456"></object><p>Short.</p></div>
  <div id="svg-wrap" style="border:1px"><svg style="fill:red" width="10"><rect width="10" height="10"/></svg><p>Diagram caption text with enough words to stay in the article.</p></div>
</article>
</body>
</html>"#;

    let read = formats(
        &Document {
            html,
            url: URL,
            base_url: URL,
            serialization: Serialization::Served,
        },
        &serde_json::from_value(json!({ "html": true, "text": true })).unwrap(),
        &Context::default(),
    );

    let main_html = read.html.as_deref().unwrap();
    let main_text = read.text.as_deref().unwrap();
    assert!(
        !main_text.contains("Loading"),
        "split loading div should be cleaned: {main_text:?}"
    );
    assert!(
        main_text.contains("ad."),
        "ad with trailing dot is not in AD_WORDS: {main_text:?}"
    );
    assert!(
        !main_text.contains("one two three"),
        "link-dense div should be cleaned: {main_text:?}"
    );
    assert!(
        main_text.contains("Latency") && main_text.contains("42ms"),
        "data table and its link-dense cell should survive: {main_text:?}"
    );
    assert!(
        main_html.contains("42ms"),
        "data table cell should survive in main_html: {main_html:?}"
    );
    assert!(
        main_html.contains("youtube.com/embed/abc123"),
        "video embed should survive: {main_html:?}"
    );
    assert!(
        main_html.contains("youtube.com/embed/obj456"),
        "object video embed with inner param URL should survive: {main_html:?}"
    );
    assert!(
        !main_html.contains("font-size:14px"),
        "presentational style stripped: {main_html:?}"
    );
    assert!(
        main_html.contains("fill:red"),
        "svg style preserved by clean_styles: {main_html:?}"
    );
}

/// Inline `ShortText`, zero-allocation empty-`<p>` pruning, and lazy-stack
/// `is_phrasing_content` preserve non-ASCII ad/loading matching, long single
/// words, nested media inside otherwise-empty paragraphs, and single-cell
/// table rewriting (#4439).
///
/// Covers: `story:6-11`
#[test]
fn inline_short_text_empty_paragraphs_and_phrasing_tables_preserve_semantics() {
    let html = concat!(
        r#"<!doctype html>
<html>
<head><title>Article Title</title></head>
<body>
<article>
  <p>First long paragraph of the main article, with enough prose and commas, to clearly establish the primary body content of this page for readability scoring and exceed the character threshold on the strict pass.</p>
  <p>Second long paragraph of the main article, also containing plenty of normal words and punctuation, so the article container is unambiguously selected as the top candidate without triggering fallback retries.</p>
  <p>Third long paragraph of the main article, bringing the total body length well past five hundred characters so that prep_article runs on the first strict pass.</p>
  <div id="unicode-ad"><p>PUBLICITÉ</p><p></p></div>
  <div id="unicode-loading"><div><span>ЗАГР</span><span>УЗКА…</span></div></div>
  <div id="long-word"><p>Supercalifragilisticexpialidocious</p><p></p></div>
  <p id="empty-ws">"#,
        "   \n\t ",
        r#"</p>
  <p id="img-only"><img src="https://example.com/photo.jpg" alt="photo"></p>
  <p id="nested-video"><span><iframe src="https://www.youtube.com/embed/vid999"></iframe></span></p>
  <table><tr><td>Ordinary prose context long enough to keep link density below twenty percent beside <a href="/a"><em>a</em> <b>b</b></a> words.</td></tr></table>
  <table><tr><td>Ordinary prose context long enough to keep link density below twenty percent beside <a href="/b"><em>lead</em> <div><p>block</p></div></a> words.</td></tr></table>
</article>
</body>
</html>"#,
    );

    let read = formats(
        &Document {
            html,
            url: URL,
            base_url: URL,
            serialization: Serialization::Served,
        },
        &serde_json::from_value(json!({ "html": true, "text": true })).unwrap(),
        &Context::default(),
    );

    let main_html = read.html.as_deref().unwrap();
    let main_text = read.text.as_deref().unwrap();
    assert!(
        !main_text.contains("PUBLICITÉ"),
        "uppercase non-ASCII ad word should be cleaned: {main_text:?}"
    );
    assert!(
        !main_text.contains("ЗАГРУЗКА"),
        "split non-ASCII loading word with ellipsis should be cleaned: {main_text:?}"
    );
    assert!(
        main_text.contains("Supercalifragilisticexpialidocious"),
        "long single word past MAX_SHORT_TEXT_CHARS must survive: {main_text:?}"
    );
    assert!(
        !main_html.contains("empty-ws"),
        "whitespace-only paragraph should be pruned: {main_html:?}"
    );
    assert!(
        main_html.contains("example.com/photo.jpg"),
        "image-only paragraph must survive: {main_html:?}"
    );
    assert!(
        main_html.contains("youtube.com/embed/vid999"),
        "paragraph with nested video iframe must survive: {main_html:?}"
    );
    assert!(
        main_html.contains("<p>Ordinary prose context long enough to keep link density below twenty percent beside <a href=\"https://kites.test/a\"><em>a</em> <b>b</b></a> words.</p>"),
        "single-cell table with multi-child phrasing link becomes <p>: {main_html:?}"
    );
    assert!(
        main_html.contains("<div>Ordinary prose context long enough to keep link density below twenty percent beside <a href=\"https://kites.test/b\"><em>lead</em> <p>block</p></a> words.</div>"),
        "single-cell table with block after phrasing child inside link becomes <div>: {main_html:?}"
    );
}
