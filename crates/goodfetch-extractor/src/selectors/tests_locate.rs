//! Tests for bounded text location on one immutable snapshot (Spec #4756,
//! ticket #4862): deepest literal/regex matching, single compilation outside
//! traversal, independent 1-node round-trip verification, distinct errors
//! (stale snapshot, invalid pattern, invalid scope, missing unique selector,
//! truncation), CSS escaping, duplicate IDs, deep nesting without recursion,
//! and zero extra work on ordinary reads.

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::{Asked, FormatsRequest};

use super::{
    DocumentSnapshot, LocateTextBounds, LocateTextError, LocateTextRequest, MatchSelector,
    SearchTruncation, SnapshotRevision, TextQuery, UniqueSelectorFailureReason, locate_text,
};
use crate::{Context, Document, Serialization, formats};

#[expect(
    clippy::disallowed_methods,
    reason = "test parses fixture HTML once to construct a DocumentSnapshot"
)]
fn parse_fixture(work: &CountedWork, html: &str) -> ParsedHtml {
    work.parse_html(Row::PageParses, html)
}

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
    assert!(matches!(
        report.matches[0].selector,
        MatchSelector::Unique(_)
    ));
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
