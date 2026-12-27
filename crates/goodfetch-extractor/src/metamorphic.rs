//! Metamorphic and conformance tests for HTML extraction (`MR-1` chunk-boundary
//! invariance and `MR-9` `html5lib-tests` tree-construction conformance, spec
//! `#4191` / `#4229`).
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: test-only html5ever parse for metamorphic conformance checks"
)]

use std::fmt::Write as _;

use goodfetch_counted_work::{CountedWork, Row};
use proptest::prelude::*;

use crate::stream::differential::{DIFF_SELECTORS, on_the_tree};
use crate::stream::{Query, StreamSelector, Streaming};

// `MR-1`: chunk-boundary invariance across arbitrary byte-level chunk splits
// (including mid-UTF-8, mid-tag, and mid-character-reference boundaries) with
// explicit non-vacuity checks proving real elements were extracted.
proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    #[test]
    fn mr1_chunk_boundary_invariance_matches_whole_pass_non_vacuously(
        title in "[A-Za-z0-9 ]{1,16}",
        items in prop::collection::vec(
            (
                "[a-z]{1,8}",
                prop::sample::select(vec!["alpha", "Café", "漢字", "🦀", "a &amp; b"]),
            ),
            1..6,
        ),
        cuts in prop::collection::vec(any::<prop::sample::Index>(), 1..20),
    ) {
        let mut body = format!("<h1>{title}</h1><nav class=\"nav\"><ul>");
        for (slug, label) in &items {
            let _ = write!(body, "<li><a href=\"/p/{slug}\">{label}</a></li>");
        }
        body.push_str("</ul></nav>");
        let html = format!(
            "<!doctype html><html><head><title>{title}</title></head><body>{body}</body></html>"
        );

        let work = CountedWork::default();
        let streaming = Streaming::new(&work);
        let selectors: Vec<StreamSelector> = DIFF_SELECTORS
            .iter()
            .map(|sel| StreamSelector::of(sel, &work).expect("valid selector"))
            .collect();
        let queries: Vec<Query<'_>> = selectors
            .iter()
            .map(|selector| Query {
                selector,
                first: false,
            })
            .collect();

        let whole = streaming.read(&html, &queries);
        let bytes = html.as_bytes();
        let mut split_points: Vec<usize> = cuts.iter().map(|c| c.index(bytes.len() + 1)).collect();
        split_points.sort_unstable();

        let mut pass = streaming.start(&queries);
        let mut from = 0;
        for &cut in split_points.iter().chain([&bytes.len()]) {
            pass.write(&bytes[from..cut]);
            from = cut;
        }
        let chunked = pass.end();

        prop_assert_eq!(&chunked, &whole);
        let results = whole.expect("well-formed HTML5 document must stream");
        // Non-vacuity: `a[href]` (index 1) and `h1` (index 2) must be non-empty.
        prop_assert_eq!(results[1].len(), items.len());
        prop_assert_eq!(results[2].len(), 1);
    }
}

/// Canonical `html5lib-tests` tree-construction vector: HTML input, CSS
/// selector, expected text values in document order, and whether `Streaming`
/// `MR-9`: `html5lib-tests` tree-construction conformance covering implied
/// document wrappers, adoption agency, foster parenting, `<pre>`/`<textarea>`
/// leading-LF stripping, RCDATA vs RAWTEXT, void elements, foreign SVG/MathML
/// breakout, and CP1252 / NUL character references — asserting exact DOM output
/// AND streaming agreement-or-safe-refusal with explicit non-vacuity checks.
#[rstest::rstest]
#[case::implied_html_head_body("<p>hello</p>", "body p", &["hello"], false)]
#[case::adoption_agency_formatting_split(
    "<!doctype html><html><head></head><body><b><p>a</b>b</p></body></html>",
    "p",
    &["ab"],
    false
)]
#[case::adoption_agency_nested_anchor(
    "<!doctype html><html><head></head><body><a href=/1>one<a href=/2>two</a></body></html>",
    "a[href]",
    &["one", "two"],
    false
)]
#[case::foster_parenting_before_table(
    "<!doctype html><html><head></head><body><table><div>fostered</div><tbody><tr><td>cell</td></tr></tbody></table></body></html>",
    "body > div",
    &["fostered"],
    false
)]
#[case::pre_and_textarea_strip_single_leading_lf(
    "<!doctype html><html><head></head><body><pre>\n\nkeep</pre><textarea>\nline</textarea></body></html>",
    "pre",
    &["\nkeep"],
    true
)]
#[case::rcdata_decodes_entities_rawtext_preserves_them(
    "<!doctype html><html><head><title>a &amp; b</title></head><body><script>var x = 'a &amp; b';</script><h1>ok</h1></body></html>",
    "title",
    &["a & b"],
    true
)]
#[case::rawtext_script_keeps_literal_entity(
    "<!doctype html><html><head></head><body><script>a &amp; b</script></body></html>",
    "script",
    &["a &amp; b"],
    true
)]
#[case::cp1252_and_named_character_references(
    "<!doctype html><html><head></head><body><p>&#x80; &#130; &copy; &amp;</p></body></html>",
    "p",
    &["\u{20AC} \u{201A} \u{00A9} &"],
    true
)]
#[case::nul_numeric_reference_maps_to_replacement_char(
    "<!doctype html><html><head></head><body><p>a&#0;b</p></body></html>",
    "p",
    &["a\u{FFFD}b"],
    true
)]
#[case::svg_html_breakout_exits_foreign_content(
    "<!doctype html><html><head></head><body><svg><p>out</p></svg></body></html>",
    "body > p",
    &["out"],
    false
)]
#[case::void_elements_have_no_children(
    "<!doctype html><html><head></head><body><div><br><a href=/p/after>after</a></div></body></html>",
    "div > a[href]",
    &["after"],
    true
)]
fn mr9_html5lib_tree_construction_and_streaming_conformance(
    #[case] html: &str,
    #[case] selector: &str,
    #[case] expected_texts: &[&str],
    #[case] expect_streamed: bool,
) {
    let work = CountedWork::default();
    let streaming = Streaming::new(&work);

    // Verify html5ever DOM tree output directly against the html5lib-tests oracle.
    let doc = work.parse_html(Row::PageParses, html);
    let matcher = work
        .compile_selector(Row::PageSelectorCompilations, selector)
        .expect("valid CSS selector");
    let texts: Vec<String> = doc
        .select_matcher(&matcher)
        .nodes()
        .iter()
        .map(|n| n.text().to_string())
        .collect();
    let expected: Vec<String> = expected_texts.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(texts, expected, "html5lib-tests DOM mismatch");
    assert!(!texts.is_empty(), "non-vacuity: case matched nothing");

    // Verify Streaming agrees identically with `on_the_tree` when accepted, or refuses cleanly.
    let sel = StreamSelector::of(selector, &work).expect("lol_html accepts selector");
    let streamed = streaming.read(
        html,
        &[Query {
            selector: &sel,
            first: false,
        }],
    );
    assert_eq!(
        streamed.is_some(),
        expect_streamed,
        "html5lib-tests streaming acceptance mismatch"
    );
    if let Some(mut read) = streamed {
        assert_eq!(
            read.remove(0),
            on_the_tree(html, selector),
            "html5lib-tests streaming diverged from tree"
        );
    }
}
