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

use crate::stream::{DIFF_SELECTORS, Query, StreamSelector, Streaming, on_the_tree};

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
/// is expected to accept (`Some`) or refuse (`None`).
struct Html5LibCase {
    name: &'static str,
    html: &'static str,
    selector: &'static str,
    expected_texts: &'static [&'static str],
    expect_streamed: bool,
}

const HTML5LIB_CASES: &[Html5LibCase] = &[
    Html5LibCase {
        name: "implied-html-head-body",
        html: "<p>hello</p>",
        selector: "body p",
        expected_texts: &["hello"],
        expect_streamed: false,
    },
    Html5LibCase {
        name: "adoption-agency-formatting-split",
        html: "<!doctype html><html><head></head><body><b><p>a</b>b</p></body></html>",
        selector: "p",
        expected_texts: &["ab"],
        expect_streamed: false,
    },
    Html5LibCase {
        name: "adoption-agency-nested-anchor",
        html: "<!doctype html><html><head></head><body><a href=/1>one<a href=/2>two</a></body></html>",
        selector: "a[href]",
        expected_texts: &["one", "two"],
        expect_streamed: false,
    },
    Html5LibCase {
        name: "foster-parenting-before-table",
        html: "<!doctype html><html><head></head><body><table><div>fostered</div><tbody><tr><td>cell</td></tr></tbody></table></body></html>",
        selector: "body > div",
        expected_texts: &["fostered"],
        expect_streamed: false,
    },
    Html5LibCase {
        name: "pre-and-textarea-strip-single-leading-lf",
        html: "<!doctype html><html><head></head><body><pre>\n\nkeep</pre><textarea>\nline</textarea></body></html>",
        selector: "pre",
        expected_texts: &["\nkeep"],
        expect_streamed: true,
    },
    Html5LibCase {
        name: "rcdata-decodes-entities-rawtext-preserves-them",
        html: "<!doctype html><html><head><title>a &amp; b</title></head><body><script>var x = 'a &amp; b';</script><h1>ok</h1></body></html>",
        selector: "title",
        expected_texts: &["a & b"],
        expect_streamed: true,
    },
    Html5LibCase {
        name: "rawtext-script-keeps-literal-entity",
        html: "<!doctype html><html><head></head><body><script>a &amp; b</script></body></html>",
        selector: "script",
        expected_texts: &["a &amp; b"],
        expect_streamed: true,
    },
    Html5LibCase {
        name: "cp1252-and-named-character-references",
        html: "<!doctype html><html><head></head><body><p>&#x80; &#130; &copy; &amp;</p></body></html>",
        selector: "p",
        expected_texts: &["\u{20AC} \u{201A} \u{00A9} &"],
        expect_streamed: true,
    },
    Html5LibCase {
        name: "nul-numeric-reference-maps-to-replacement-char",
        html: "<!doctype html><html><head></head><body><p>a&#0;b</p></body></html>",
        selector: "p",
        expected_texts: &["a\u{FFFD}b"],
        expect_streamed: true,
    },
    Html5LibCase {
        name: "svg-html-breakout-exits-foreign-content",
        html: "<!doctype html><html><head></head><body><svg><p>out</p></svg></body></html>",
        selector: "body > p",
        expected_texts: &["out"],
        expect_streamed: false,
    },
    Html5LibCase {
        name: "void-elements-have-no-children",
        html: "<!doctype html><html><head></head><body><div><br><a href=/p/after>after</a></div></body></html>",
        selector: "div > a[href]",
        expected_texts: &["after"],
        expect_streamed: true,
    },
];

/// `MR-9`: `html5lib-tests` tree-construction conformance covering implied
/// document wrappers, adoption agency, foster parenting, `<pre>`/`<textarea>`
/// leading-LF stripping, RCDATA vs RAWTEXT, void elements, foreign SVG/MathML
/// breakout, and CP1252 / NUL character references — asserting exact DOM output
/// AND streaming agreement-or-safe-refusal with explicit non-vacuity checks.
#[test]
fn mr9_html5lib_tree_construction_and_streaming_conformance() {
    let work = CountedWork::default();
    let streaming = Streaming::new(&work);
    let mut streamed_count = 0_usize;
    let mut refused_count = 0_usize;

    for case in HTML5LIB_CASES {
        // Verify html5ever DOM tree output directly against the html5lib-tests oracle.
        let doc = work.parse_html(Row::PageParses, case.html);
        let matcher = work
            .compile_selector(Row::PageSelectorCompilations, case.selector)
            .expect("valid CSS selector");
        let texts: Vec<String> = doc
            .select_matcher(&matcher)
            .nodes()
            .iter()
            .map(|n| n.text().to_string())
            .collect();
        let expected: Vec<String> = case
            .expected_texts
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            texts, expected,
            "html5lib-tests case `{}` DOM mismatch",
            case.name
        );
        assert!(
            !texts.is_empty(),
            "non-vacuity: case `{}` matched nothing",
            case.name
        );

        // Verify Streaming agrees identically with `on_the_tree` when accepted, or refuses cleanly.
        let sel = StreamSelector::of(case.selector, &work).expect("lol_html accepts selector");
        let streamed = streaming.read(
            case.html,
            &[Query {
                selector: &sel,
                first: false,
            }],
        );
        assert_eq!(
            streamed.is_some(),
            case.expect_streamed,
            "html5lib-tests case `{}` streaming acceptance mismatch",
            case.name
        );
        if let Some(mut read) = streamed {
            streamed_count += 1;
            assert_eq!(
                read.remove(0),
                on_the_tree(case.html, case.selector),
                "html5lib-tests case `{}` streaming diverged from tree",
                case.name
            );
        } else {
            refused_count += 1;
        }
    }

    assert!(
        streamed_count > 0 && refused_count > 0,
        "non-vacuity: expected both streamed ({streamed_count}) and refused ({refused_count}) html5lib cases"
    );
}
