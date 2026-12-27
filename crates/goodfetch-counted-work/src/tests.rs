#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a test's own parse, on no page's path"
)]
use std::collections::{BTreeMap, BTreeSet};

use super::{CountedWork, Row};

#[test]
fn each_parse_counts_once_on_every_clone_and_no_other_value() {
    let (work, other) = (CountedWork::default(), CountedWork::default());
    let clone = work.clone();

    let parsed = work.parse_html(Row::PageParses, "<p>one</p>");
    let _ = clone.parse_html(Row::PageParses, "<p>two</p>");

    let paragraph = work.literal_selector(Row::PageSelectorCompilations, "p");
    assert_eq!(parsed.select_matcher(&paragraph).text().as_ref(), "one");
    assert_eq!(
        (work.read(Row::PageParses), other.read(Row::PageParses)),
        (2, 0)
    );
}

/// A parsed tree is `Send` (`dom_query`'s `atomic` tendrils), so a page's one
/// tree can move to the task that keeps it and be read there (#2109, #1918).
#[test]
fn a_parsed_tree_is_send_so_one_task_can_keep_it_and_read_it() {
    fn moved<T: Send>(value: T) -> T {
        value
    }
    let work = CountedWork::default();
    let parsed = moved(work.parse_html(Row::PageParses, "<p class=one>one</p>"));

    let paragraph = work.literal_selector(Row::PageSelectorCompilations, "p.one");
    assert_eq!(parsed.select_matcher(&paragraph).text().as_ref(), "one");
}

/// Each counted function counts one unit on its row whether or not its work
/// succeeds, and answers what the raw call answers.
#[test]
fn a_compilation_or_an_opening_counts_one_on_its_row_and_answers_as_the_raw_call() {
    let work = CountedWork::default();
    let row = Row::PageSelectorCompilations;
    let compiled = (
        work.compile_selector(row, "p").is_some(),
        work.compile_selector(row, "p[").is_some(),
        work.compile_regex(row, "a+").is_ok(),
        work.compile_regex(row, "a(").is_ok(),
        work.compile_glob(row, "*.rs").is_ok(),
        work.compile_glob(row, "***").is_ok(),
    );
    let folder = tempfile::tempdir().unwrap();
    let inner = folder.path().join("a/b");
    let file = inner.join("c");
    let files = Row::PageFileOpens;
    work.create_dir_all(files, &inner).unwrap();
    work.open_file(
        files,
        std::fs::OpenOptions::new().create(true).append(true),
        &file,
    )
    .unwrap();
    let missing = work.open_file(
        files,
        std::fs::OpenOptions::new().read(true),
        &inner.join("d"),
    );

    assert_eq!(
        (compiled, work.read(row), work.read(files), missing.is_err()),
        ((true, false, true, false, true, false), 6, 3, true)
    );
}

/// Each row is named as the register names it, `<entry>.<work>` with an
/// entry such as `F1` and a work of one or two words, and no two rows share
/// a name or a metric's labels, Shared path and work; each Shared path
/// belongs to one register entry, the part of its rows' names before the
/// dot.
#[test]
fn each_row_has_its_own_register_name_and_labels_and_its_path_one_entry() {
    let mut names = BTreeSet::new();
    let mut labels = BTreeSet::new();
    let mut entries: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut misnamed = Vec::new();
    for row in Row::ALL {
        let mut parts = row.name().split('.');
        let entry = parts.next().unwrap_or_default();
        let work: Vec<&str> = parts.collect();
        let (letter, number) = entry.split_at(entry.len().min(1));
        let shaped = letter.chars().all(|letter| letter.is_ascii_uppercase())
            && !letter.is_empty()
            && !number.is_empty()
            && number.chars().all(|digit| digit.is_ascii_digit())
            && (1..=2).contains(&work.len())
            && work.iter().all(|word| {
                !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            });
        if !shaped || !names.insert(row.name()) || !labels.insert((row.path(), row.work())) {
            misnamed.push(row.name());
        }
        entries.entry(row.path()).or_default().insert(entry);
    }
    let shared: Vec<&str> = entries
        .iter()
        .filter(|(_, of)| of.len() > 1)
        .map(|(path, _)| *path)
        .collect();

    assert_eq!((misnamed, shared), (Vec::new(), Vec::new()));
}

/// `Row::ALL` sizes the counts, so a row left out of it would index past them.
#[test]
fn each_row_counts_on_its_own() {
    let work = CountedWork::default();

    work.count(Row::SinkWriterReads);

    assert_eq!(
        Row::ALL
            .into_iter()
            .filter(|row| work.read(*row) != 0)
            .collect::<Vec<_>>(),
        [Row::SinkWriterReads]
    );
}

/// The engine's cache compiles each text once, counted on its miss, and
/// answers every later lookup from what it kept, a selector that does not
/// parse included; a selector of the Clean-up rules is kept apart for each
/// version of them.
#[test]
fn a_kept_compilation_counts_once_for_its_text_and_its_rules_version() {
    let work = CountedWork::default();
    let row = Row::PageSelectorCompilations;
    let answers = (0..3)
        .map(|_| {
            (
                work.selector(row, "p").is_some(),
                work.selector(row, "p[").is_some(),
                work.parse_html(Row::PageParses, "<h1>a</h1>")
                    .select_matcher(&work.literal_selector(row, "h1"))
                    .nodes()[0]
                    .is_match(&work.literal_selector(row, "h1, h2")),
                work.rules_selector(row, "version-a", "p").is_some(),
                work.rules_selector(row, "version-b", "p").is_some(),
                work.regex(row, "a+").is_ok(),
                work.regex(row, "a(").is_ok(),
                work.glob(row, "*.rs").is_ok(),
                work.glob(row, "***").is_ok(),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        (answers[0], answers[0] == answers[2], work.read(row)),
        (
            (true, false, true, true, true, true, false, true, false),
            true,
            10
        )
    );
}

/// Maximum element depth from the document root (`<html>` is 1, `<body>` is 2).
fn max_element_depth(parsed: &super::ParsedHtml) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(parsed.root(), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        let next_depth = if node.is_element() { depth + 1 } else { depth };
        deepest = deepest.max(next_depth);
        for child in node.children_it(false) {
            stack.push((child, next_depth));
        }
    }
    deepest
}

#[test]
fn parse_html_bounds_dom_depth_to_512_and_keeps_deep_text() {
    let work = CountedWork::default();
    let depth = 12_000;
    let html = format!(
        "<!doctype html><html><body>{}<p>Deep text</p><script>var secret = 1;</script><style>.x{{color:red}}</style>{}<p id=after>After</p></body></html>",
        "<div>".repeat(depth),
        "</div>".repeat(depth),
    );

    let parsed = work.parse_html(Row::PageParses, &html);

    assert_eq!(max_element_depth(&parsed), super::MAX_HTML_NESTING_DEPTH);
    let body_text = parsed.body().unwrap().text();
    assert!(
        body_text.contains("Deep text"),
        "body text was {body_text:?}"
    );
    assert!(
        !body_text.contains("secret") && !body_text.contains("color:red"),
        "script/style body leaked into visible text: {body_text:?}"
    );
    let after = work.literal_selector(Row::PageSelectorCompilations, "body > p#after");
    assert_eq!(parsed.select_matcher(&after).text().as_ref(), "After");
}

#[test]
fn parse_html_handles_adversarial_deep_patterns_within_depth_cap() {
    let work = CountedWork::default();
    let alternating = format!(
        "<body>{}Inner{}</body>",
        "<div><span>".repeat(5_000),
        "</span></div>".repeat(5_000),
    );
    let mismatched = format!(
        "<body>{}{}Leaf</body>",
        "<div>".repeat(510),
        "</span><div>".repeat(5_000),
    );
    let templates = format!(
        "<body>{}<p>Inside</p>{}</body>",
        "<template>".repeat(2_000),
        "</template>".repeat(2_000),
    );

    for (label, html) in [
        ("alternating", alternating),
        ("mismatched", mismatched),
        ("templates", templates),
    ] {
        let parsed = work.parse_html(Row::PageParses, &html);
        assert!(
            max_element_depth(&parsed) <= super::MAX_HTML_NESTING_DEPTH,
            "{label}: element depth {} exceeded {}",
            max_element_depth(&parsed),
            super::MAX_HTML_NESTING_DEPTH
        );
    }
}

#[test]
fn parse_html_keeps_normal_documents_within_depth_512_unchanged() {
    let work = CountedWork::default();
    // `html` (1) -> `body` (2) -> 508 `div`s (510) -> `p` (511) -> `em` (512).
    let depth = super::MAX_HTML_NESTING_DEPTH - 4;
    let html = format!(
        "<!doctype html><html><head><title>Ok</title></head><body>{}<img src=\"a.png\"><p>Hello <em>world</em></p>{}</body></html>",
        "<div>".repeat(depth),
        "</div>".repeat(depth),
    );

    let parsed = work.parse_html(Row::PageParses, &html);

    assert_eq!(max_element_depth(&parsed), super::MAX_HTML_NESTING_DEPTH);
    let em = work.literal_selector(Row::PageSelectorCompilations, "p > em");
    assert_eq!(parsed.select_matcher(&em).text().as_ref(), "world");
    let img = work.literal_selector(Row::PageSelectorCompilations, "img");
    assert_eq!(parsed.select_matcher(&img).length(), 1);
}

#[test]
fn parse_html_preserves_trailing_structure_after_unclosed_tags_at_depth_512() {
    let work = CountedWork::default();
    let depth = super::MAX_HTML_NESTING_DEPTH - 2; // html(1) + body(2) + 510 divs = 512
    for (label, inner) in [
        ("unclosed_p", "<p>Deep text"),
        ("unclosed_li", "<ul><li>Deep item"),
        ("unclosed_span", "<span>Deep <em>inline"),
    ] {
        let html = format!(
            "<!doctype html><html><body>{}{inner}{}<a href=\"/next\">Next</a><p id=\"after\">After</p></body></html>",
            "<div>".repeat(depth),
            "</div>".repeat(depth),
        );
        let parsed = work.parse_html(Row::PageParses, &html);
        assert!(
            max_element_depth(&parsed) <= super::MAX_HTML_NESTING_DEPTH,
            "{label}: exceeded max depth"
        );
        let link = work.literal_selector(Row::PageSelectorCompilations, "body > a[href='/next']");
        assert_eq!(
            parsed.select_matcher(&link).text().as_ref(),
            "Next",
            "{label}: trailing link was swallowed"
        );
        let after = work.literal_selector(Row::PageSelectorCompilations, "body > p#after");
        assert_eq!(
            parsed.select_matcher(&after).text().as_ref(),
            "After",
            "{label}: trailing paragraph was swallowed"
        );
    }
}

#[test]
fn parse_html_bounds_foster_parented_adversarial_html_in_linear_time() {
    let work = CountedWork::default();
    let html = format!(
        "<body><table><div>{}{}</body>",
        "<div>".repeat(509),
        "</span><div>".repeat(10_000),
    );
    let parsed = work.parse_html(Row::PageParses, &html);
    assert!(
        max_element_depth(&parsed) <= super::MAX_HTML_NESTING_DEPTH,
        "foster-parented adversarial HTML exceeded depth cap: {}",
        max_element_depth(&parsed)
    );
}

proptest::proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    #[test]
    fn parse_html_matches_dom_query_within_depth_512(
        tokens in proptest::collection::vec(
            proptest::sample::select(vec![
                "<div>", "</div>", "<p>", "</p>", "<span>", "</span>",
                "<ul>", "</ul>", "<li>", "</li>", "<table>", "</table>",
                "<tr>", "</tr>", "<td>", "</td>", "<b>", "</b>",
                "<a href=\"/x\">", "</a>", "<br>", "<img src=\"x\">",
                "<template>", "</template>", "text ",
            ]),
            1..80,
        )
    ) {
        let html = format!("<!doctype html><html><head><title>T</title></head><body>{}</body></html>", tokens.concat());
        #[expect(
            clippy::disallowed_types,
            reason = "proptest compares depth-capped parse_html against uncapped dom_query::Document (issue 3614)"
        )]
        let expected = dom_query::Document::from(html.as_str());
        let work = CountedWork::default();
        let actual = work.parse_html(Row::PageParses, &html);
        let actual_html = actual.html();
        let expected_html = expected.html();
        proptest::prop_assert_eq!(actual_html.as_ref(), expected_html.as_ref());
    }
}

/// Whether `work` has built its selectors', its regular expressions' and
/// its globs' cache, in that order.
fn caches_built(work: &CountedWork) -> [bool; 3] {
    let compiled = &work.0.compiled;
    [
        compiled.selectors.count().is_some(),
        compiled.regexes.count().is_some(),
        compiled.globs.count().is_some(),
    ]
}

/// A `CountedWork` builds no cache as it is built, so one nothing compiles
/// through, as an owner's placeholder, builds none; the first text of a kind
/// asked for builds that kind's cache and no other's, and counting builds
/// none.
#[test]
fn a_cache_is_built_by_the_first_text_of_its_kind_and_none_before() {
    let work = CountedWork::default();
    let row = Row::PageSelectorCompilations;
    work.count(row);
    let unused = caches_built(&work);
    let _ = work.regex(row, "a+");
    let regex = caches_built(&work);
    let _ = work.glob(row, "*.rs");
    let glob = caches_built(&work);
    let _ = work.selector(row, "p");

    assert_eq!(
        (unused, regex, glob, caches_built(&work)),
        (
            [false, false, false],
            [false, true, false],
            [false, true, true],
            [true, true, true]
        )
    );
}

/// The cache holds at most [`crate::compiled::CAPACITY`] compilations: one over
/// it evicts one kept before rather than grows.
#[test]
fn a_compilation_over_the_bound_evicts_rather_than_grows() {
    let work = CountedWork::default();
    let row = Row::PageSelectorCompilations;
    let over = crate::compiled::CAPACITY + 2_048;
    for class in 0..over {
        let _ = work.selector(row, &format!(".c{class}"));
    }
    assert_eq!(work.read(row), over);

    // Re-querying every inserted selector must suffer cache misses because a
    // cache bounded at CAPACITY cannot retain all `over` entries at once.
    for class in 0..over {
        let _ = work.selector(row, &format!(".c{class}"));
    }
    assert!(
        work.read(row) > over,
        "re-querying {over} selectors never recompiled (count stayed at {}), so none were evicted",
        work.read(row)
    );
}
