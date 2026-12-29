//! Tests for bounded text location on one immutable snapshot (Spec #4756,
//! ticket #4862): deepest literal/regex matching, single compilation outside
//! traversal, independent 1-node round-trip verification, distinct errors
//! (stale snapshot, invalid pattern, invalid scope, missing unique selector,
//! truncation), CSS escaping, duplicate IDs, deep nesting without recursion,
//! and zero extra work on ordinary reads.

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::{Asked, FormatsRequest};

use super::super::{
    DocumentSnapshot, LocateTextBounds, LocateTextError, LocateTextRequest, MatchSelector,
    SearchTruncation, SnapshotRevision, TextQuery, UniqueSelectorFailureReason, locate_text,
};
use super::parse_fixture;
use crate::{Context, Document, Serialization, formats};

const CARDS_AND_FOOTER_HTML: &str = r#"<!doctype html>
<html>
<head>
  <style>.price { color: green; } /* $19.99 in css */</style>
  <script>const hidden = "$19.99";</script>
</head>
<body>
  <main id="catalog">
    <ul class="cards">
      <li class="card" data-sku="sku-1">
        <h2 class="title">Alpha Pack</h2>
        <div class="pricing"><span class="price">$19.99</span></div>
      </li>
      <li class="card" data-sku="sku-2">
        <h2 class="title">Beta Pack</h2>
        <div class="pricing"><span class="price">$29.50</span></div>
      </li>
      <li class="card" data-sku="sku-3">
        <h2 class="title">Gamma Pack</h2>
        <div class="pricing"><span class="price">$19.99</span></div>
      </li>
    </ul>
  </main>
  <footer id="site-footer">
    <p>Starting at <span class="price">$19.99</span> per month</p>
  </footer>
</body>
</html>"#;

/// Ticket #4862 Slice 1: deepest literal matches are returned once each in
/// document order, excluding ancestor wrappers, `<script>`/`<style>` text,
/// and out-of-scope footer nodes; every returned selector independently
/// round-trips to the exact single matched node on the same snapshot.
#[test]
fn deepest_literal_matches_in_order_with_round_trip_verified_unique_selectors() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, CARDS_AND_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(CARDS_AND_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let request = LocateTextRequest {
        query: TextQuery::Literal {
            needle: "$19.99".to_owned(),
            case_sensitive: true,
        },
        scope: Some("main#catalog".to_owned()),
        expected_revision: Some(revision.clone()),
        bounds: LocateTextBounds::default(),
    };

    let report = locate_text(&snapshot, &request, &work).expect("valid literal locate request");
    assert_eq!(report.revision, revision);
    assert_eq!(report.truncation, None);
    assert!(report.all_selectors_unique());
    assert_eq!(report.unique_selector_failures(), 0);

    // Only the two deepest <span class="price"> inside #catalog match; neither
    // their parent <div class="pricing">/<li class="card"> nor the footer matches.
    assert_eq!(report.matches.len(), 2);
    assert_eq!(report.matches[0].tag, "span");
    assert_eq!(report.matches[0].text, "$19.99");
    assert_eq!(report.matches[0].matched_text, "$19.99");
    assert_eq!(report.matches[1].tag, "span");
    assert_eq!(report.matches[1].text, "$19.99");
    assert!(report.matches[0].element_index < report.matches[1].element_index);

    // Independently round-trip each returned selector on the same snapshot.
    let mut matched_ids = Vec::new();
    for item in &report.matches {
        let MatchSelector::Unique(selector) = &item.selector else {
            panic!("expected unique selector, got {:?}", item.selector);
        };
        let matcher = work
            .selector(Row::PageSelectorCompilations, selector.as_str())
            .expect("returned selector must compile as valid CSS");
        let found = tree.select_matcher(&matcher);
        assert_eq!(
            found.nodes().len(),
            1,
            "selector `{}` must match exactly one node",
            selector.as_str()
        );
        assert_eq!(found.nodes()[0].text().trim(), "$19.99");
        matched_ids.push(found.nodes()[0].id);
    }
    assert_ne!(
        matched_ids[0], matched_ids[1],
        "each match selector must resolve to its distinct node"
    );
}

/// Regex matching compiles the pattern once outside traversal, matches deepest
/// nodes in document order, and adds zero extra HTML parses, tree copies,
/// readability runs, file opens, or cached recompilations on repeat calls.
#[test]
fn regex_match_compiles_once_outside_traversal_and_verifies_every_match() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, CARDS_AND_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(CARDS_AND_FOOTER_HTML));

    let parses_before = work.read(Row::PageParses);
    let copies_before = work.read(Row::PageTreeCopies);
    let readability_before = work.read(Row::PageReadabilityRuns);
    let opens_before = work.read(Row::PageFileOpens);

    let request = LocateTextRequest {
        query: TextQuery::Regex {
            pattern: r"\$\d+\.\d{2}".to_owned(),
        },
        scope: None,
        expected_revision: None,
        bounds: LocateTextBounds::default(),
    };

    let report = locate_text(&snapshot, &request, &work).expect("valid regex locate");
    assert_eq!(report.truncation, None);
    assert!(report.all_selectors_unique());
    let texts: Vec<&str> = report
        .matches
        .iter()
        .map(|m| m.matched_text.as_str())
        .collect();
    assert_eq!(texts, vec!["$19.99", "$29.50", "$19.99", "$19.99"]);

    // Verify F1 budgets: zero additional parses, tree copies, readability runs, or opens.
    assert_eq!(work.read(Row::PageParses), parses_before);
    assert_eq!(work.read(Row::PageTreeCopies), copies_before);
    assert_eq!(work.read(Row::PageReadabilityRuns), readability_before);
    assert_eq!(work.read(Row::PageFileOpens), opens_before);

    // Repeating the same query hits CountedWork's compilation cache: 0 new compilations.
    let compilations_after_first = work.read(Row::PageSelectorCompilations);
    let second = locate_text(&snapshot, &request, &work).expect("cached regex locate");
    assert_eq!(second, report);
    assert_eq!(
        work.read(Row::PageSelectorCompilations),
        compilations_after_first
    );
}

/// Case-insensitive literal matching finds text spanning inline children on
/// the deepest enclosing element without compiling any regular expression.
#[test]
fn case_insensitive_literal_spans_inline_children_on_deepest_enclosing_element() {
    let html = r#"<html><body>
      <section id="summary">
        <p class="total">Total: <strong>100</strong> EUR</p>
        <p class="note">No currency here</p>
      </section>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));

    let request = LocateTextRequest {
        query: TextQuery::Literal {
            needle: "100 eur".to_owned(),
            case_sensitive: false,
        },
        scope: None,
        expected_revision: None,
        bounds: LocateTextBounds::default(),
    };

    let report = locate_text(&snapshot, &request, &work).expect("literal locate");
    assert_eq!(report.matches.len(), 1);
    assert_eq!(report.matches[0].tag, "p");
    assert_eq!(report.matches[0].text, "Total: 100 EUR");
    assert_eq!(report.matches[0].matched_text, "100 EUR");
    assert!(matches!(
        report.matches[0].selector,
        MatchSelector::Unique(_)
    ));

    // Unicode case-folding expansion (Turkish dotted `İ` lowercases to 2 code points)
    // must match without panicking on byte offsets.
    let unicode_html = r#"<html><body><p id="city">Route: İstanbul hub</p></body></html>"#;
    let unicode_tree = parse_fixture(&work, unicode_html);
    let unicode_snap =
        DocumentSnapshot::new(&unicode_tree, SnapshotRevision::from_html(unicode_html));
    let unicode_report = locate_text(
        &unicode_snap,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "hub".to_owned(),
                case_sensitive: false,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("unicode literal locate");
    assert_eq!(unicode_report.matches.len(), 1);
    assert_eq!(unicode_report.matches[0].matched_text, "hub");
}

/// Stale snapshot revision, invalid pattern (regex & empty literal), and
/// invalid scope selector are reported as distinct errors; stale snapshot
/// refuses before compiling any pattern or selector.
#[test]
fn stale_snapshot_invalid_pattern_and_invalid_scope_fail_distinctly() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, CARDS_AND_FOOTER_HTML);
    let actual_rev = SnapshotRevision::new("doc:rev-2").expect("non-empty revision");
    let stale_rev = SnapshotRevision::new("doc:rev-1").expect("non-empty revision");
    let snapshot = DocumentSnapshot::new(&tree, actual_rev.clone());

    let compilations_before = work.read(Row::PageSelectorCompilations);
    let stale_err = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Regex {
                pattern: r"\$\d+".to_owned(),
            },
            scope: Some("main#catalog".to_owned()),
            expected_revision: Some(stale_rev.clone()),
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect_err("stale revision must be refused");
    assert_eq!(
        stale_err,
        LocateTextError::StaleSnapshot {
            expected: stale_rev,
            actual: actual_rev,
        }
    );
    assert_eq!(
        work.read(Row::PageSelectorCompilations),
        compilations_before,
        "stale snapshot must fail before compiling pattern or scope"
    );

    let invalid_regex = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Regex {
                pattern: "[unclosed".to_owned(),
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect_err("invalid regex must fail distinctly");
    assert!(matches!(
        invalid_regex,
        LocateTextError::InvalidPattern { .. }
    ));

    let empty_literal = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "   \t\n ".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect_err("whitespace-only literal must fail as InvalidPattern");
    assert!(matches!(
        empty_literal,
        LocateTextError::InvalidPattern { .. }
    ));

    let invalid_scope = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: Some("div >> span".to_owned()),
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect_err("invalid CSS scope must fail as InvalidScope");
    assert!(matches!(
        invalid_scope,
        LocateTextError::InvalidScope { .. }
    ));

    let empty_scope = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: Some("   ".to_owned()),
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect_err("whitespace-only scope must fail as InvalidScope");
    assert!(matches!(empty_scope, LocateTextError::InvalidScope { .. }));
}

/// When no unique CSS selector can be produced within the configured depth or
/// strategy bounds, each affected match explicitly reports `NotUnique` with
/// failure reason and smallest observed match count, never returning a
/// multi-match selector.
#[test]
fn missing_unique_selector_is_reported_explicitly_without_returning_ambiguous_selector() {
    let html = r#"<html><body>
      <div class="group">
        <div class="wrap"><div class="inner"><div class="leaf"><span class="price">$19.99</span></div></div></div>
      </div>
      <div class="group">
        <div class="wrap"><div class="inner"><div class="leaf"><span class="price">$19.99</span></div></div></div>
      </div>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));

    // Depth 2 cannot reach the distinguishing `.group` ancestor (4 hops up),
    // even with positional selectors enabled.
    let shallow = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_selector_depth: 2,
                allow_positional_selectors: true,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("locate succeeds with explicit NotUnique reporting");

    assert_eq!(shallow.matches.len(), 2);
    assert!(!shallow.all_selectors_unique());
    assert_eq!(shallow.unique_selector_failures(), 2);
    for item in &shallow.matches {
        let MatchSelector::NotUnique(failure) = &item.selector else {
            panic!("expected NotUnique within depth 2, got {:?}", item.selector);
        };
        assert_eq!(
            failure.reason,
            UniqueSelectorFailureReason::AmbiguousWithinBounds
        );
        assert_eq!(failure.smallest_match_count, Some(2));
        assert!(failure.candidates_tried >= 1);
    }

    // With non-positional mode on identical cards, semantic selectors also
    // report AmbiguousWithinBounds distinctly.
    let non_positional = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                allow_positional_selectors: false,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("locate succeeds with explicit NotUnique reporting");
    assert_eq!(non_positional.unique_selector_failures(), 2);

    // With full depth + positional enabled, both resolve uniquely and round-trip.
    let full = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("locate succeeds");
    assert!(full.all_selectors_unique());
}

/// Traversal and output bounds (`max_nodes_visited`, `max_matches`,
/// `max_depth`) stop work deterministically and report truncation distinctly.
#[test]
fn bounded_traversal_and_output_limits_report_truncation_explicitly() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, CARDS_AND_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(CARDS_AND_FOOTER_HTML));

    let max_matches_report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_matches: 1,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("max_matches bounded locate");
    assert_eq!(max_matches_report.matches.len(), 1);
    assert_eq!(
        max_matches_report.truncation,
        Some(SearchTruncation::MaxMatches { limit: 1 })
    );

    let max_nodes_report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_nodes_visited: 3,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("max_nodes_visited bounded locate");
    assert_eq!(max_nodes_report.nodes_visited, 3);
    assert_eq!(
        max_nodes_report.matches.len(),
        0,
        "truncated ancestor wrapper must never be reported as a deepest match"
    );
    assert_eq!(
        max_nodes_report.truncation,
        Some(SearchTruncation::MaxNodesVisited { limit: 3 })
    );

    let max_depth_report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_depth: 1,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("max_depth bounded locate");
    assert_eq!(
        max_depth_report.matches.len(),
        0,
        "depth-truncated ancestors must never be reported as deepest matches"
    );
    assert_eq!(
        max_depth_report.truncation,
        Some(SearchTruncation::MaxDepth { limit: 1 })
    );
}

/// Nested scope roots are deduplicated (no match reported twice), special CSS
/// characters in IDs/classes/attributes escape cleanly, duplicate IDs fall
/// back to verified positional chains, and deep trees traverse iteratively.
#[test]
fn handles_nested_scopes_css_escaping_duplicate_ids_and_deep_trees() {
    let html = r#"<html><body>
      <div class="box">
        <div class="box" id="123:price.eu">
          <span class="w-1/2 sm:text-lg" data-testid='a"b\c'>€42.00</span>
        </div>
      </div>
      <div id="dup"><span class="val">DUP-VAL</span></div>
      <div id="dup"><span class="val">DUP-VAL</span></div>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));

    // Nested `.box` scope roots must yield the euro span exactly once.
    let nested = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "€42.00".to_owned(),
                case_sensitive: true,
            },
            scope: Some(".box".to_owned()),
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("nested scope locate");
    assert_eq!(nested.matches.len(), 1);
    assert!(nested.all_selectors_unique());

    // Duplicate `id="dup"` must not fool selector synthesis into stopping at `#dup`.
    let dup = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "DUP-VAL".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("duplicate id locate");
    assert_eq!(dup.matches.len(), 2);
    assert!(dup.all_selectors_unique());
    for item in &dup.matches {
        let MatchSelector::Unique(sel) = &item.selector else {
            panic!("expected verified unique selector despite duplicate id");
        };
        let matcher = work
            .selector(Row::PageSelectorCompilations, sel.as_str())
            .expect("valid CSS");
        assert_eq!(tree.select_matcher(&matcher).nodes().len(), 1);
    }

    // Deeply nested HTML (250 levels) traverses iteratively without stack overflow.
    let mut deep_html = String::from("<html><body>");
    for _ in 0..250 {
        deep_html.push_str("<div>");
    }
    deep_html.push_str("<span>deep-needle</span>");
    for _ in 0..250 {
        deep_html.push_str("</div>");
    }
    deep_html.push_str("</body></html>");
    let deep_tree = parse_fixture(&work, &deep_html);
    let deep_snap = DocumentSnapshot::new(&deep_tree, SnapshotRevision::from_html(&deep_html));
    let deep_report = locate_text(
        &deep_snap,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "deep-needle".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_depth: 512,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("iterative deep tree walk");
    assert_eq!(deep_report.matches.len(), 1);
    assert_eq!(deep_report.matches[0].text, "deep-needle");
}

/// Ordinary `formats` reads incur zero extra parses, tree copies, selector
/// compilations, or readability runs from the existence of `selectors`.
#[test]
fn ordinary_formats_read_incurs_zero_selector_locator_work() {
    let work = CountedWork::default();
    let context = Context {
        work: work.clone(),
        ..Context::default()
    };
    let doc = Document {
        html: CARDS_AND_FOOTER_HTML,
        url: "https://catalog.test/",
        base_url: "https://catalog.test/",
        serialization: Serialization::Served,
    };
    let request = FormatsRequest {
        links: Some(Asked),
        ..FormatsRequest::default()
    };
    let _ = formats(&doc, &request, &context);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(work.read(Row::PageTreeCopies), 0);
    assert_eq!(work.read(Row::PageSelectorCompilations), 0);
    assert_eq!(work.read(Row::PageReadabilityRuns), 0);
}

/// Across three distinct snapshots sharing one `CountedWork`, `locate_text`
/// with a regex compiles the pattern once and adds zero HTML parses, tree
/// copies, readability runs, or file opens.
#[test]
fn three_snapshot_regex_locate_reuses_compiled_pattern_and_preserves_f1_counts() {
    let work = CountedWork::default();
    let docs = [
        r#"<html><body><span id="p1">$10.00</span></body></html>"#,
        r#"<html><body><span id="p2">$20.00</span></body></html>"#,
        r#"<html><body><span id="p3">$30.00</span></body></html>"#,
    ];
    let trees: Vec<ParsedHtml> = docs.iter().map(|html| parse_fixture(&work, html)).collect();
    let parses_before = work.read(Row::PageParses);
    let copies_before = work.read(Row::PageTreeCopies);
    let readability_before = work.read(Row::PageReadabilityRuns);
    let opens_before = work.read(Row::PageFileOpens);

    for (idx, (html, tree)) in docs.iter().zip(&trees).enumerate() {
        let snapshot = DocumentSnapshot::new(tree, SnapshotRevision::from_html(html));
        let report = locate_text(
            &snapshot,
            &LocateTextRequest {
                query: TextQuery::Regex {
                    pattern: r"\$\d+\.\d{2}".to_owned(),
                },
                scope: None,
                expected_revision: None,
                bounds: LocateTextBounds::default(),
            },
            &work,
        )
        .expect("valid regex locate");
        assert_eq!(report.matches.len(), 1);
        assert_eq!(
            report.matches[0].matched_text,
            format!("${}.00", (idx + 1) * 10)
        );
        assert!(report.all_selectors_unique());
    }

    assert_eq!(work.read(Row::PageParses), parses_before);
    assert_eq!(work.read(Row::PageTreeCopies), copies_before);
    assert_eq!(work.read(Row::PageReadabilityRuns), readability_before);
    assert_eq!(work.read(Row::PageFileOpens), opens_before);
    // 1 regex compile + 3 distinct `#p1`/`#p2`/`#p3` selector verifies = 4 total.
    assert_eq!(work.read(Row::PageSelectorCompilations), 4);
}

/// Regression (R1 Disp-B1a): when one branch is depth-truncated while a sibling
/// leaf completes within `max_depth`, only the complete leaf is returned as a
/// deepest match and the truncated branch container is never falsely matched.
#[test]
fn partial_depth_truncation_keeps_complete_shallow_matches_and_omits_truncated_ancestors() {
    let html = r#"<html><body>
      <p id="shallow">Price: $19.99</p>
      <div id="deep"><section><span class="price">$19.99</span></section></div>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));

    let report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_depth: 1,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("partial depth-truncated locate");

    assert_eq!(
        report.truncation,
        Some(SearchTruncation::MaxDepth { limit: 1 })
    );
    assert_eq!(report.matches.len(), 1);
    assert_eq!(report.matches[0].tag, "p");
    assert_eq!(report.matches[0].text, "Price: $19.99");
}

/// Regression (R1 Disp-B1b): `max_nodes_visited` bounds total node work even
/// when visited ancestor wrappers enclose thousands of unvisited descendants.
#[test]
fn deep_wrappers_over_many_unvisited_descendants_respect_max_nodes_visited() {
    let mut html = String::from("<html><body>");
    for _ in 0..80 {
        html.push_str("<div>");
    }
    for _ in 0..10_000 {
        html.push_str("<span>$19.99</span>");
    }
    for _ in 0..80 {
        html.push_str("</div>");
    }
    html.push_str("</body></html>");

    let work = CountedWork::default();
    let tree = parse_fixture(&work, &html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(&html));

    let report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$19.99".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_nodes_visited: 80,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("bounded traversal over deep wrappers");

    assert_eq!(report.nodes_visited, 80);
    assert_eq!(report.matches.len(), 0);
    assert_eq!(
        report.truncation,
        Some(SearchTruncation::MaxNodesVisited { limit: 80 })
    );
}

/// Regression (R1 Disp-B2): case-insensitive literal search matches Greek final
/// sigma consistently across uppercase (`ΚΟΣΜΟΣ`), final (`κοσμος`), and
/// medial (`κοσμοσ`) forms while preserving the original-case matched slice.
#[test]
fn case_insensitive_literal_matches_greek_final_sigma_consistently() {
    let html = r#"<html><body><p id="greek">ΚΟΣΜΟΣ</p></body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));

    let self_match = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "ΚΟΣΜΟΣ".to_owned(),
                case_sensitive: false,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("Greek uppercase self-match");
    assert_eq!(self_match.matches.len(), 1);
    assert_eq!(self_match.matches[0].matched_text, "ΚΟΣΜΟΣ");

    let final_sigma = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "κοσμος".to_owned(),
                case_sensitive: false,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("Greek final-sigma match");
    assert_eq!(final_sigma.matches.len(), 1);
    assert_eq!(final_sigma.matches[0].matched_text, "ΚΟΣΜΟΣ");

    let medial_sigma = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "κοσμοσ".to_owned(),
                case_sensitive: false,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("Greek medial-sigma match");
    assert_eq!(medial_sigma.matches.len(), 1);
    assert_eq!(medial_sigma.matches[0].matched_text, "ΚΟΣΜΟΣ");
}

/// Regression (R1 Disp-N1): whitespace-padded stable attributes and IDs are
/// preserved verbatim (not trimmed) so non-positional unique selector synthesis
/// succeeds and round-trips cleanly.
#[test]
fn whitespace_padded_stable_attr_and_id_produce_verified_unique_selectors() {
    let html = r#"<html><body>
      <span data-testid=" price-1 ">ATTR-TARGET</span>
      <span data-testid="price-1">OTHER-ATTR</span>
      <div id=" box ">ID-TARGET</div>
      <div id="box">OTHER-ID</div>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));
    let non_positional = LocateTextBounds {
        allow_positional_selectors: false,
        ..LocateTextBounds::default()
    };

    let attr_report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "ATTR-TARGET".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: non_positional,
        },
        &work,
    )
    .expect("padded data-testid locate");
    assert_eq!(attr_report.matches.len(), 1);
    let MatchSelector::Unique(attr_sel) = &attr_report.matches[0].selector else {
        panic!("expected unique selector for padded data-testid");
    };
    let attr_matcher = work
        .selector(Row::PageSelectorCompilations, attr_sel.as_str())
        .expect("valid CSS");
    assert_eq!(tree.select_matcher(&attr_matcher).nodes().len(), 1);
    assert_eq!(
        tree.select_matcher(&attr_matcher).nodes()[0].text().trim(),
        "ATTR-TARGET"
    );

    let id_report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "ID-TARGET".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: non_positional,
        },
        &work,
    )
    .expect("padded id locate");
    assert_eq!(id_report.matches.len(), 1);
    let MatchSelector::Unique(id_sel) = &id_report.matches[0].selector else {
        panic!("expected unique selector for padded id");
    };
    let id_matcher = work
        .selector(Row::PageSelectorCompilations, id_sel.as_str())
        .expect("valid CSS");
    assert_eq!(tree.select_matcher(&id_matcher).nodes().len(), 1);
    assert_eq!(
        tree.select_matcher(&id_matcher).nodes()[0].text().trim(),
        "ID-TARGET"
    );
}

/// Regression (R1 Disp-N4a): collapsing ASCII whitespace inline ensures large
/// leading indentation does not consume `max_node_text_bytes` before visible text.
#[test]
fn large_leading_whitespace_does_not_exhaust_node_text_byte_cap() {
    let mut html = String::from("<html><body><p id=\"padded\">");
    for _ in 0..70_000 {
        html.push(' ');
    }
    html.push_str("Visible Price $42.00</p></body></html>");

    let work = CountedWork::default();
    let tree = parse_fixture(&work, &html);
    let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(&html));

    let report = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "$42.00".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_node_text_bytes: 64,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("locate past leading whitespace");
    assert_eq!(report.matches.len(), 1);
    assert_eq!(report.matches[0].text, "Visible Price $42.00");
}

/// Regression (R2-B1): bottom-up `build_visited_node_text` must preserve the
/// truncation flag across UTF-8, space+char, empty-text-truncated-child, and
/// default 64 KiB cap boundaries so later sibling text is never spliced onto
/// truncated descendant text.
#[test]
fn truncated_child_text_never_splices_later_siblings_at_byte_cap_boundaries() {
    let work = CountedWork::default();

    // (1) UTF-8 boundary drop on first child (`abcd€` at cap=5 -> `abcd`, truncated).
    // (2) Space+char boundary drop on first child (`abc €` at cap=5 -> `abc`, truncated).
    // (4) Truncated middle child (`a` + `bcde€` + `y` at cap=6 -> `abcde`, truncated).
    // (5) Empty-text truncated children (with and without leading whitespace).
    let cases = [
        ("<div><span>abcd€</span><b>f</b></div>", 5, "abcdf"),
        ("<div><span>abc €</span><b>f</b></div>", 5, "abc f"),
        ("<div><span>a</span><b>bcde€</b><i>y</i></div>", 6, "abcdey"),
        ("<div><span>€</span>a</div>", 2, "a"),
        ("<div><span>€</span><b>a</b><i>b</i></div>", 2, "ab"),
        ("<div><span> €</span>a</div>", 2, "a"),
        ("<div><span>a</span><b>€</b><i>b</i></div>", 2, "ab"),
        ("<div><span>a</span><b> €</b><i>b</i></div>", 2, "ab"),
        ("<div><span>a</span><b> 😀</b><i>b</i></div>", 3, "a b"),
        ("<div>a</div>", 0, "a"),
    ];

    for (snippet, cap, phantom_needle) in cases {
        let html = format!("<html><body>{snippet}</body></html>");
        let tree = parse_fixture(&work, &html);
        let snapshot = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(&html));
        let report = locate_text(
            &snapshot,
            &LocateTextRequest {
                query: TextQuery::Literal {
                    needle: phantom_needle.to_owned(),
                    case_sensitive: true,
                },
                scope: None,
                expected_revision: None,
                bounds: LocateTextBounds {
                    max_node_text_bytes: cap,
                    ..LocateTextBounds::default()
                },
            },
            &work,
        )
        .expect("bounded cap locate");
        assert_eq!(
            report.matches.len(),
            0,
            "phantom splice matched `{phantom_needle}` at cap={cap} in `{snippet}`: {:?}",
            report.matches
        );
    }

    // Empty-text truncated first child followed by a matching leaf: only `<b>`
    // matches `"a"` (its own text), never the truncated `<div>` container.
    let leaf_html = "<html><body><div><span>€</span><b>a</b></div></body></html>";
    let leaf_tree = parse_fixture(&work, leaf_html);
    let leaf_snap = DocumentSnapshot::new(&leaf_tree, SnapshotRevision::from_html(leaf_html));
    let leaf_report = locate_text(
        &leaf_snap,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "a".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_node_text_bytes: 2,
                ..LocateTextBounds::default()
            },
        },
        &work,
    )
    .expect("empty truncated child leaf locate");
    assert_eq!(leaf_report.matches.len(), 1);
    assert_eq!(leaf_report.matches[0].tag, "b");
}

/// Regression (R2-B1): at the default 64 KiB cap (`65_534 * 'a' + 100 * '€'`
/// followed by `<b>XY</b>`), `span` drops the first 3-byte `€` at byte `65_534`
/// (`< 65_536`) and must latch truncation so `div` never splices `XY` to form
/// a phantom `"aaXY"` match.
#[test]
fn default_64k_cap_boundary_never_splices_sibling_after_dropped_utf8_char() {
    let work = CountedWork::default();
    let mut cap64k_html = String::with_capacity(66_000);
    cap64k_html.push_str("<html><body><div><span>");
    for _ in 0..65_534 {
        cap64k_html.push('a');
    }
    for _ in 0..100 {
        cap64k_html.push('€');
    }
    cap64k_html.push_str("</span><b>XY</b></div></body></html>");
    let cap64k_tree = parse_fixture(&work, &cap64k_html);
    let cap64k_snap =
        DocumentSnapshot::new(&cap64k_tree, SnapshotRevision::from_html(&cap64k_html));
    let cap64k_report = locate_text(
        &cap64k_snap,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "aaXY".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("default 64 KiB cap locate");
    assert_eq!(
        cap64k_report.matches.len(),
        0,
        "default 64 KiB cap must not splice sibling `XY` after dropped UTF-8 char"
    );
}

/// Oversized caller-supplied bounds (such as `usize::MAX` / `u32::MAX`) are
/// clamped to `LocateTextBounds::HARD_MAX_*` safety ceilings.
#[test]
fn locate_text_clamps_oversized_bounds_to_hard_safety_ceilings() {
    let work = CountedWork::default();
    let html = "<html><body><p>Alpha</p></body></html>";
    let tree = parse_fixture(&work, html);
    let snap = DocumentSnapshot::new(&tree, SnapshotRevision::from_html(html));

    let report = locate_text(
        &snap,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "Alpha".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds {
                max_nodes_visited: usize::MAX,
                max_depth: usize::MAX,
                max_matches: usize::MAX,
                max_node_text_bytes: usize::MAX,
                max_selector_depth: usize::MAX,
                max_selector_candidates: usize::MAX,
                allow_positional_selectors: true,
            },
        },
        &work,
    )
    .expect("clamped bounds locate");

    assert_eq!(
        report.limits.max_nodes_visited,
        LocateTextBounds::HARD_MAX_NODES_VISITED
    );
    assert_eq!(report.limits.max_depth, LocateTextBounds::HARD_MAX_DEPTH);
    assert_eq!(
        report.limits.max_matches,
        LocateTextBounds::HARD_MAX_MATCHES
    );
    assert_eq!(
        report.limits.max_node_text_bytes,
        LocateTextBounds::HARD_MAX_NODE_TEXT_BYTES
    );
    assert_eq!(
        report.limits.max_selector_depth,
        LocateTextBounds::HARD_MAX_SELECTOR_DEPTH
    );
    assert_eq!(
        report.limits.max_selector_candidates,
        LocateTextBounds::HARD_MAX_SELECTOR_CANDIDATES
    );
}

/// `locate_text_html` refuses stale revisions, invalid patterns, and invalid
/// scopes before parsing HTML (0 `F1.parses`).
#[test]
fn locate_text_html_skips_html_parse_on_stale_or_invalid_inputs() {
    use super::super::locate_text_html;

    let work = CountedWork::default();
    let html = "<html><body><p>Alpha</p></body></html>";
    let actual = SnapshotRevision::from_html(html);

    let stale = locate_text_html(
        html,
        actual.clone(),
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "Alpha".to_owned(),
                case_sensitive: true,
            },
            scope: None,
            expected_revision: SnapshotRevision::new("stale-rev"),
            bounds: LocateTextBounds::default(),
        },
        &work,
    );
    assert!(matches!(stale, Err(LocateTextError::StaleSnapshot { .. })));

    let bad_regex = locate_text_html(
        html,
        actual.clone(),
        &LocateTextRequest {
            query: TextQuery::Regex {
                pattern: "[unterminated".to_owned(),
            },
            scope: None,
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    );
    assert!(matches!(
        bad_regex,
        Err(LocateTextError::InvalidPattern { .. })
    ));

    let bad_scope = locate_text_html(
        html,
        actual,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "Alpha".to_owned(),
                case_sensitive: true,
            },
            scope: Some("div >>>".to_owned()),
            expected_revision: None,
            bounds: LocateTextBounds::default(),
        },
        &work,
    );
    assert!(matches!(
        bad_scope,
        Err(LocateTextError::InvalidScope { .. })
    ));
    assert_eq!(
        work.read(Row::PageParses),
        0,
        "stale/invalid locate_text_html inputs must perform zero HTML parses"
    );
}
