//! Tests for example-based related-node selector suggestion on one immutable
//! snapshot within a bounded subtree (Spec #4756, ticket #4863): repeated
//! cards, unrelated footer exclusion, ambiguity reporting, exact same-snapshot
//! reproduction, unreproducible omission, stale/ambiguous/out-of-scope
//! refusals, table columns, applied limits, `#4862` -> `#4863` composition,
//! and F1 counted-work invariance.

use goodfetch_counted_work::{CountedWork, Row};

use super::super::{
    AmbiguityReason, DocumentSnapshot, ElementIndex, ExampleLocator, ExampleTarget,
    LocateTextBounds, LocateTextRequest, SnapshotRevision, SuggestRelatedBounds,
    SuggestRelatedError, SuggestRelatedRequest, SuggestTruncation, TextQuery, locate_text,
    suggest_related, verify_group_selector,
};
use super::parse_fixture;

const REPEATED_CARDS_PROMO_FOOTER_HTML: &str = r#"<!doctype html>
<html>
<body>
  <main id="catalog">
    <ul class="cards">
      <li class="card" data-sku="sku-1">
        <h2 class="title">Alpha Pack</h2>
        <span class="price">$10</span>
      </li>
      <li class="card" data-sku="sku-2">
        <h2 class="title">Beta Pack</h2>
        <span class="price">$20</span>
      </li>
      <li class="card" data-sku="sku-3">
        <h2 class="title">Gamma Pack</h2>
        <span class="price">$30</span>
      </li>
    </ul>
    <aside class="promo">
      <span class="price">$99</span>
    </aside>
  </main>
  <footer id="site-footer">
    <div class="card">
      <span class="price">$0</span>
    </div>
  </footer>
</body>
</html>"#;

/// Ticket #4863 Slice 1: selecting one example among repeated cards with a
/// sibling promo and an unrelated footer respects the declared subtree
/// boundary, excludes the footer, reports ambiguity between narrow card
/// prices and broader catalog prices, and independently reproduces every
/// returned group on the same snapshot.
#[test]
fn suggests_reproducible_card_group_respects_subtree_boundary_and_reports_ambiguity() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let request = SuggestRelatedRequest {
        example: ExampleTarget {
            revision: revision.clone(),
            locator: ExampleLocator::Selector(r#"li[data-sku="sku-1"] > span.price"#.to_owned()),
        },
        subtree_scope: Some("main#catalog".to_owned()),
        bounds: SuggestRelatedBounds::default(),
    };

    let report = suggest_related(&snapshot, &request, &work).expect("valid suggest request");
    assert_eq!(report.revision, revision);
    assert_eq!(report.example.tag, "span");
    assert_eq!(report.example.text, "$10");
    assert!(report.example.is_example);
    assert!(report.suggestions.len() >= 2);

    // First (most coherent) suggestion captures the exact 3 card prices
    // ($10, $20, $30), excluding both promo ($99) and footer ($0).
    let primary = &report.suggestions[0];
    let primary_texts: Vec<&str> = primary.members.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(primary_texts, vec!["$10", "$20", "$30"]);
    assert_eq!(primary.total_matched, 3);
    assert!(!primary.heterogeneous_parents);
    assert_eq!(primary.container_signatures, vec!["li.card"]);
    assert!(primary.members[0].is_example);
    assert!(!primary.members[1].is_example);

    // Broader subtree suggestion (including promo $99, still excluding footer $0)
    // exposes ambiguity with mixed container signatures.
    assert!(report.ambiguity.is_ambiguous);
    assert!(report.ambiguity.distinct_group_count >= 2);
    assert!(
        report
            .ambiguity
            .reasons
            .iter()
            .any(|reason| matches!(reason, AmbiguityReason::MultipleCandidateGroups { .. }))
    );
    assert!(
        report
            .ambiguity
            .reasons
            .iter()
            .any(|reason| matches!(reason, AmbiguityReason::MixedContainersInCandidate { .. }))
    );

    // Every suggestion must independently reproduce its exact members on the
    // same snapshot and NEVER match the footer's "$0" node.
    for suggestion in &report.suggestions {
        let matcher = work
            .selector(Row::PageSelectorCompilations, suggestion.selector.as_str())
            .expect("verified suggestion must compile");
        let selection = tree.select_matcher(&matcher);
        assert_eq!(selection.nodes().len(), suggestion.total_matched);
        let texts: Vec<String> = selection
            .nodes()
            .iter()
            .map(|n| n.text().trim().to_owned())
            .collect();
        assert!(
            !texts.iter().any(|t| t == "$0"),
            "suggestion `{}` leaked into unrelated footer",
            suggestion.selector.as_str()
        );
        let reported_texts: Vec<&str> =
            suggestion.members.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, reported_texts);

        let expected_indices: Vec<ElementIndex> =
            suggestion.members.iter().map(|m| m.element_index).collect();
        assert!(
            verify_group_selector(
                &snapshot,
                suggestion.selector.as_str(),
                &expected_indices,
                Some("main#catalog"),
                &work,
            )
            .is_some(),
            "returned suggestion must pass independent group verification"
        );
    }
}

/// Clean repeated cards with no competing group inside the declared subtree
/// yield one coherent, unambiguous suggestion.
#[test]
fn clean_repeated_cards_within_subtree_produce_single_unambiguous_group() {
    let html = r#"<html><body>
      <section id="items">
        <article class="card"><span class="price">$10</span></article>
        <article class="card"><span class="price">$20</span></article>
        <article class="card"><span class="price">$30</span></article>
      </section>
      <footer><span class="price">$999</span></footer>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let revision = SnapshotRevision::from_html(html);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    "#items > article:nth-of-type(1) > span.price".to_owned(),
                ),
            },
            subtree_scope: Some("#items".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect("clean suggest");

    assert_eq!(report.suggestions.len(), 1);
    assert!(!report.ambiguity.is_ambiguous);
    assert_eq!(report.ambiguity.distinct_group_count, 1);
    assert_eq!(report.ambiguity.reasons, Vec::new());
    let texts: Vec<&str> = report.suggestions[0]
        .members
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(texts, vec!["$10", "$20", "$30"]);
}

/// Stale examples, ambiguous example selectors, and out-of-subtree examples
/// are refused distinctly; stale examples perform zero selector compilations.
#[test]
fn refuses_stale_ambiguous_and_out_of_subtree_examples_distinctly() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let current = SnapshotRevision::new("page:rev-5").expect("non-empty revision");
    let stale = SnapshotRevision::new("page:rev-4").expect("non-empty revision");
    let snapshot = DocumentSnapshot::new(&tree, current.clone());

    let compiles_before = work.read(Row::PageSelectorCompilations);
    let stale_err = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: stale.clone(),
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("stale example must be refused");
    assert_eq!(
        stale_err,
        SuggestRelatedError::StaleExample {
            expected: stale,
            actual: current.clone(),
        }
    );
    assert_eq!(
        work.read(Row::PageSelectorCompilations),
        compiles_before,
        "stale example refusal must run before any selector compilation"
    );

    let ambiguous_err = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current.clone(),
                locator: ExampleLocator::Selector("span.price".to_owned()),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("ambiguous example selector must be refused");
    assert_eq!(
        ambiguous_err,
        SuggestRelatedError::AmbiguousExample {
            selector: "span.price".to_owned(),
            match_count: 5,
        }
    );

    let outside_err = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current,
                locator: ExampleLocator::Selector("#site-footer span.price".to_owned()),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("example outside declared subtree must be refused");
    assert_eq!(
        outside_err,
        SuggestRelatedError::ExampleOutsideSubtree {
            scope: "main#catalog".to_owned(),
        }
    );
}

/// Missing examples and invalid example or scope CSS selectors are refused
/// distinctly.
#[test]
fn refuses_missing_and_invalid_example_or_scope_selectors_distinctly() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let current = SnapshotRevision::new("page:rev-5").expect("non-empty revision");
    let snapshot = DocumentSnapshot::new(&tree, current.clone());

    let bad_example = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current.clone(),
                locator: ExampleLocator::Selector("div >> span".to_owned()),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("invalid example selector must be refused");
    assert!(matches!(
        bad_example,
        SuggestRelatedError::InvalidExampleSelector { .. }
    ));

    let missing_sel = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current.clone(),
                locator: ExampleLocator::Selector("#does-not-exist".to_owned()),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("missing example selector must fail");
    assert!(matches!(
        missing_sel,
        SuggestRelatedError::ExampleNotFound { .. }
    ));

    let missing_idx = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current.clone(),
                locator: ExampleLocator::Element(ElementIndex(999)),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("out-of-range element index must fail");
    assert!(matches!(
        missing_idx,
        SuggestRelatedError::ExampleNotFound { .. }
    ));

    let bad_scope = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current.clone(),
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("div >> main".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("invalid scope must fail");
    assert!(matches!(
        bad_scope,
        SuggestRelatedError::InvalidScope { .. }
    ));

    let missing_scope = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: current,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("#no-such-subtree".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect_err("missing scope must fail");
    assert_eq!(
        missing_scope,
        SuggestRelatedError::ScopeNotFound {
            selector: "#no-such-subtree".to_owned(),
        }
    );
}

/// Unreproducible or boundary-crossing selectors are omitted by both
/// `verify_group_selector` and `suggest_related` (never returned as verified).
#[test]
fn omits_unreproducible_and_boundary_leaking_suggestions() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect("suggest");
    let card_indices: Vec<ElementIndex> = report.suggestions[0]
        .members
        .iter()
        .map(|m| m.element_index)
        .collect();

    // Unscoped `span.price` matches 5 nodes (including footer) -> cannot
    // reproduce the 3 card indices or stay inside `main#catalog`.
    assert!(
        verify_group_selector(
            &snapshot,
            "span.price",
            &card_indices,
            Some("main#catalog"),
            &work
        )
        .is_none()
    );
    // Invalid CSS syntax -> omitted.
    assert!(
        verify_group_selector(
            &snapshot,
            "div >> span",
            &card_indices,
            Some("main#catalog"),
            &work
        )
        .is_none()
    );
    // Subset mismatch (claims only first 2 cards when selector matches 3) -> omitted.
    assert!(
        verify_group_selector(
            &snapshot,
            report.suggestions[0].selector.as_str(),
            &card_indices[..2],
            Some("main#catalog"),
            &work
        )
        .is_none()
    );
}

/// Deeply nested unanchorable containers inside a declared subtree sharing
/// class names with an out-of-scope footer omit boundary-leaking candidates
/// and report `omitted_unreproducible >= 1`.
#[test]
fn omits_boundary_leaking_unanchored_container_candidates() {
    let work = CountedWork::default();
    let deep_html = r#"<html><body>
      <section class="target-scope">
        <div class="b1"><div><div><div><div><div><div>
          <ul class="shared-list">
            <li class="row"><span class="v" data-testid="ex-a1">A1</span></li>
            <li class="row"><span class="v">A2</span></li>
          </ul>
        </div></div></div></div></div></div></div>
        <div class="b2"><div><div><div><div><div><div>
          <ul class="shared-list">
            <li class="row"><span class="v">B1</span></li>
            <li class="row"><span class="v">B2</span></li>
          </ul>
        </div></div></div></div></div></div></div>
      </section>
      <footer class="unrelated">
        <div><div><div><div><div><div><div>
          <ul class="shared-list">
            <li class="row"><span class="v">F1</span></li>
            <li class="row"><span class="v">F2</span></li>
          </ul>
        </div></div></div></div></div></div></div>
      </footer>
    </body></html>"#;
    let deep_tree = parse_fixture(&work, deep_html);
    let deep_rev = SnapshotRevision::from_html(deep_html);
    let deep_snap = DocumentSnapshot::new(&deep_tree, deep_rev.clone());
    let deep_report = suggest_related(
        &deep_snap,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: deep_rev,
                locator: ExampleLocator::Selector(r#"span[data-testid="ex-a1"]"#.to_owned()),
            },
            subtree_scope: Some("section.target-scope".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect("deep scoped suggest");

    assert!(
        deep_report.omitted_unreproducible >= 1,
        "unanchored leaking candidate must be omitted and counted"
    );
    assert_ne!(deep_report.suggestions.len(), 0);
    for s in &deep_report.suggestions {
        let texts: Vec<&str> = s.members.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["A1", "A2", "B1", "B2"]);
    }
}

/// Composing `#4862` (`locate_text`) into `#4863` (`suggest_related`) on one
/// `DocumentSnapshot` works via `ElementIndex` + `SnapshotRevision` with zero
/// extra HTML parses, tree copies, readability runs, or file opens, and also
/// handles table column positional suggestions cleanly.
#[test]
fn composes_with_locate_text_on_same_snapshot_and_suggests_table_columns() {
    let html = r#"<html><body>
      <table id="prices">
        <thead><tr><th>Country</th><th>Before tax</th><th>After tax</th></tr></thead>
        <tbody>
          <tr><td>France</td><td>100</td><td>120</td></tr>
          <tr><td>Germany</td><td>200</td><td>238</td></tr>
          <tr><td>Spain</td><td>150</td><td>181</td></tr>
        </tbody>
      </table>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let revision = SnapshotRevision::from_html(html);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let parses_before = work.read(Row::PageParses);
    let copies_before = work.read(Row::PageTreeCopies);
    let readability_before = work.read(Row::PageReadabilityRuns);
    let opens_before = work.read(Row::PageFileOpens);

    let located = locate_text(
        &snapshot,
        &LocateTextRequest {
            query: TextQuery::Literal {
                needle: "100".to_owned(),
                case_sensitive: true,
            },
            scope: Some("table#prices".to_owned()),
            expected_revision: Some(revision),
            bounds: LocateTextBounds::default(),
        },
        &work,
    )
    .expect("locate 100");
    assert_eq!(located.matches.len(), 1);

    let suggested = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: located.revision,
                locator: ExampleLocator::Element(located.matches[0].element_index),
            },
            subtree_scope: Some("table#prices tbody".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect("suggest column");

    // Primary suggestion isolates the exact 2nd column (Before tax: 100, 200, 150).
    let col_suggestion = suggested
        .suggestions
        .iter()
        .find(|s| {
            s.members
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>()
                == vec!["100", "200", "150"]
        })
        .expect("should suggest the Before tax column");
    assert_eq!(col_suggestion.total_matched, 3);
    assert!(col_suggestion.members[0].is_example);

    // Zero extra parses, tree copies, readability runs, or file opens.
    assert_eq!(work.read(Row::PageParses), parses_before);
    assert_eq!(work.read(Row::PageTreeCopies), copies_before);
    assert_eq!(work.read(Row::PageReadabilityRuns), readability_before);
    assert_eq!(work.read(Row::PageFileOpens), opens_before);

    // Repeat call hits CountedWork's selector cache (0 new compilations).
    let compiles_after = work.read(Row::PageSelectorCompilations);
    let repeat = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: snapshot.revision().clone(),
                locator: ExampleLocator::Element(located.matches[0].element_index),
            },
            subtree_scope: Some("table#prices tbody".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect("cached suggest");
    assert_eq!(repeat, suggested);
    assert_eq!(work.read(Row::PageSelectorCompilations), compiles_after);
}

/// Output and traversal bounds (`max_members_per_suggestion`, `max_suggestions`,
/// `max_candidates_evaluated`, `max_nodes_visited`) are strictly enforced and
/// explicitly reported in `truncation` and `limits`.
#[test]
fn enforces_and_reports_suggestion_member_candidate_and_node_limits() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let member_limited = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: revision.clone(),
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_members_per_suggestion: 2,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("member-limited suggest");
    assert_eq!(member_limited.suggestions[0].total_matched, 3);
    assert_eq!(member_limited.suggestions[0].members.len(), 2);
    assert!(member_limited.suggestions[0].members_truncated);
    assert_eq!(
        member_limited.truncation,
        Some(SuggestTruncation::MaxMembersPerSuggestion { limit: 2 })
    );

    let suggestion_limited = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: revision.clone(),
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_suggestions: 1,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("suggestion-limited suggest");
    assert_eq!(suggestion_limited.suggestions.len(), 1);
    assert_eq!(
        suggestion_limited.truncation,
        Some(SuggestTruncation::MaxSuggestions { limit: 1 })
    );

    let candidate_limited = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: revision.clone(),
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_candidates_evaluated: 1,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("candidate-limited suggest");
    assert_eq!(candidate_limited.candidates_evaluated, 1);
    assert_eq!(
        candidate_limited.truncation,
        Some(SuggestTruncation::MaxCandidatesEvaluated { limit: 1 })
    );

    let node_limited = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_nodes_visited: 2,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("node-limited suggest");
    assert_eq!(
        node_limited.truncation,
        Some(SuggestTruncation::MaxNodesVisited { limit: 2 })
    );

    // Zero node visit budget refuses even ElementIndex(0).
    let zero_budget_err = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: snapshot.revision().clone(),
                locator: ExampleLocator::Element(ElementIndex(0)),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds {
                max_nodes_visited: 0,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect_err("max_nodes_visited=0 must refuse ElementIndex(0)");
    assert!(matches!(
        zero_budget_err,
        SuggestRelatedError::ExampleNotFound { .. }
    ));
}

/// Comma-separated `subtree_scope` selectors stay inside the declared
/// subtrees and never generate precedence-broken suggestions leaking outside.
#[test]
fn comma_separated_subtree_scope_never_leaks_to_unrelated_footer() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog, aside.promo".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    )
    .expect("comma-separated scope must succeed");

    assert_ne!(report.suggestions.len(), 0);
    let primary_texts: Vec<&str> = report.suggestions[0]
        .members
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(primary_texts, vec!["$10", "$20", "$30"]);
    for suggestion in &report.suggestions {
        assert!(
            !suggestion.members.iter().any(|m| m.text == "$0"),
            "comma-scoped suggestion `{}` must never include footer",
            suggestion.selector.as_str()
        );
    }
}

/// Regression (R1 Disp-B5a / Std-NIT-1 / Spec-NIT-2): a declared subtree whose
/// element count equals `max_nodes_visited` reports `truncation == None`
/// (no off-by-one false truncation).
#[test]
fn subtree_matching_exact_max_nodes_visited_does_not_report_false_truncation() {
    let html = r#"<html><body>
      <ul id="items">
        <li class="item">Alpha</li>
        <li class="item">Beta</li>
      </ul>
    </body></html>"#;
    let work = CountedWork::default();
    let tree = parse_fixture(&work, html);
    let revision = SnapshotRevision::from_html(html);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector("#items > li:nth-of-type(1)".to_owned()),
            },
            subtree_scope: Some("#items".to_owned()),
            bounds: SuggestRelatedBounds {
                max_nodes_visited: 3,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("exact-fit subtree suggest");

    assert_eq!(report.truncation, None);
    assert_eq!(report.suggestions.len(), 1);
    assert_eq!(report.suggestions[0].total_matched, 2);
}

/// Regression (R1 Disp-B5b): when a declared subtree contains more elements
/// than `max_nodes_visited`, valid in-subtree selectors are still verified and
/// returned rather than falsely rejected as `Unreproducible`.
#[test]
fn large_subtree_exceeding_max_nodes_visited_still_returns_valid_in_subtree_suggestions() {
    use std::fmt::Write as _;

    let mut html = String::from("<html><body><main id=\"catalog\"><ul class=\"cards\">");
    for idx in 0..20 {
        let _ = write!(
            html,
            "<li class=\"card\" data-sku=\"sku-{idx}\"><span class=\"price\">${idx}</span></li>"
        );
    }
    html.push_str("</ul></main><footer><span class=\"price\">$999</span></footer></body></html>");

    let work = CountedWork::default();
    let tree = parse_fixture(&work, &html);
    let revision = SnapshotRevision::from_html(&html);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-0"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_nodes_visited: 15,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("large subtree suggest");

    assert_eq!(
        report.truncation,
        Some(SuggestTruncation::MaxNodesVisited { limit: 15 })
    );
    assert_eq!(report.omitted_unreproducible, 0);
    assert_ne!(report.suggestions.len(), 0);
    assert_eq!(report.suggestions[0].total_matched, 20);
    assert!(
        !report.suggestions[0]
            .members
            .iter()
            .any(|m| m.text == "$999")
    );
}

/// Regression (R1 Disp-B6a): `max_candidates_evaluated == 0` returns
/// immediately with zero candidate or anchor selector compilations beyond
/// resolving the scope and example.
#[test]
fn zero_max_candidates_evaluated_performs_no_anchor_or_candidate_compilations() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_candidates_evaluated: 0,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("zero-candidate suggest");

    assert_eq!(report.candidates_evaluated, 0);
    assert_eq!(report.suggestions.len(), 0);
    assert_eq!(
        report.truncation,
        Some(SuggestTruncation::MaxCandidatesEvaluated { limit: 0 })
    );
    // Only scope (`main#catalog`) + example selector = 2 compilations total.
    assert_eq!(work.read(Row::PageSelectorCompilations), 2);
}

/// Regression (R1 Disp-B6b): deep repeating ancestor chains stay bounded by
/// `max_candidates_evaluated` instead of executing `8 * max_ancestor_depth`
/// hidden `unique_anchor_for` selector compilations.
#[test]
fn deep_repeating_ancestors_stay_bounded_by_max_candidates_evaluated() {
    let mut html = String::from("<html><body><main>");
    // 8 levels of nested repeating containers with anonymous wrappers so anchor
    // synthesis has to work if unbounded.
    for _ in 0..8 {
        html.push_str("<div><div><section><article>");
    }
    html.push_str("<span class=\"p\" data-testid=\"target\">$1</span><span class=\"p\">$2</span>");
    for _ in 0..8 {
        html.push_str("</article><article><span class=\"p\">$3</span></article></section></div><div></div></div>");
    }
    html.push_str("</main></body></html>");

    let work = CountedWork::default();
    let tree = parse_fixture(&work, &html);
    let revision = SnapshotRevision::from_html(&html);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(r#"span[data-testid="target"]"#.to_owned()),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds {
                max_candidates_evaluated: 1,
                max_ancestor_depth: 8,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("bounded deep repeating suggest");

    assert_eq!(report.candidates_evaluated, 1);
    assert_eq!(
        report.truncation,
        Some(SuggestTruncation::MaxCandidatesEvaluated { limit: 1 })
    );
    // 1 example + <=2 anchor queries + 1 evaluated candidate <= 4 compilations total.
    assert!(
        work.read(Row::PageSelectorCompilations) <= 4,
        "hidden anchor queries bypassed max_candidates_evaluated: {}",
        work.read(Row::PageSelectorCompilations)
    );
}

/// Regression (R1 Disp-N2 / Spec-NIT-1): `max_suggestions: 1` still preserves
/// `MultipleCandidateGroups` ambiguity evidence when 2+ distinct groups exist.
#[test]
fn max_suggestions_one_preserves_multiple_candidate_groups_ambiguity() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_suggestions: 1,
                ..SuggestRelatedBounds::default()
            },
        },
        &work,
    )
    .expect("max_suggestions=1 suggest");

    assert_eq!(report.suggestions.len(), 1);
    assert_eq!(
        report.truncation,
        Some(SuggestTruncation::MaxSuggestions { limit: 1 })
    );
    assert!(report.ambiguity.is_ambiguous);
    assert!(report.ambiguity.distinct_group_count >= 2);
    assert!(report.ambiguity.reasons.iter().any(|r| matches!(
        r,
        AmbiguityReason::MultipleCandidateGroups {
            distinct_group_count
        } if *distinct_group_count >= 2
    )));
}

/// Oversized caller-supplied bounds (such as `usize::MAX` / `u32::MAX`) are
/// clamped to `SuggestRelatedBounds::HARD_MAX_*` safety ceilings.
#[test]
fn suggest_related_clamps_oversized_bounds_to_hard_safety_ceilings() {
    let work = CountedWork::default();
    let tree = parse_fixture(&work, REPEATED_CARDS_PROMO_FOOTER_HTML);
    let revision = SnapshotRevision::from_html(REPEATED_CARDS_PROMO_FOOTER_HTML);
    let snapshot = DocumentSnapshot::new(&tree, revision.clone());

    let report = suggest_related(
        &snapshot,
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision,
                locator: ExampleLocator::Selector(
                    r#"li[data-sku="sku-1"] > span.price"#.to_owned(),
                ),
            },
            subtree_scope: Some("main#catalog".to_owned()),
            bounds: SuggestRelatedBounds {
                max_nodes_visited: usize::MAX,
                max_suggestions: usize::MAX,
                max_members_per_suggestion: usize::MAX,
                max_candidates_evaluated: usize::MAX,
                max_ancestor_depth: usize::MAX,
                max_node_text_bytes: usize::MAX,
                include_singleton: false,
            },
        },
        &work,
    )
    .expect("clamped bounds suggest");

    assert_eq!(
        report.limits.max_nodes_visited,
        SuggestRelatedBounds::HARD_MAX_NODES_VISITED
    );
    assert_eq!(
        report.limits.max_suggestions,
        SuggestRelatedBounds::HARD_MAX_SUGGESTIONS
    );
    assert_eq!(
        report.limits.max_members_per_suggestion,
        SuggestRelatedBounds::HARD_MAX_MEMBERS_PER_SUGGESTION
    );
    assert_eq!(
        report.limits.max_candidates_evaluated,
        SuggestRelatedBounds::HARD_MAX_CANDIDATES_EVALUATED
    );
    assert_eq!(
        report.limits.max_ancestor_depth,
        SuggestRelatedBounds::HARD_MAX_ANCESTOR_DEPTH
    );
    assert_eq!(
        report.limits.max_node_text_bytes,
        SuggestRelatedBounds::HARD_MAX_NODE_TEXT_BYTES
    );
}

/// `suggest_related_html` refuses stale revisions and invalid CSS syntax
/// before parsing HTML (0 `F1.parses`).
#[test]
fn suggest_related_html_skips_html_parse_on_stale_or_invalid_inputs() {
    use super::super::suggest_related_html;

    let work = CountedWork::default();
    let html = REPEATED_CARDS_PROMO_FOOTER_HTML;
    let actual = SnapshotRevision::from_html(html);

    let stale = suggest_related_html(
        html,
        actual.clone(),
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: SnapshotRevision::new("stale-rev").expect("non-empty"),
                locator: ExampleLocator::Element(ElementIndex(0)),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    );
    assert!(matches!(
        stale,
        Err(SuggestRelatedError::StaleExample { .. })
    ));

    let bad_scope = suggest_related_html(
        html,
        actual.clone(),
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: actual.clone(),
                locator: ExampleLocator::Element(ElementIndex(0)),
            },
            subtree_scope: Some("main >>>".to_owned()),
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    );
    assert!(matches!(
        bad_scope,
        Err(SuggestRelatedError::InvalidScope { .. })
    ));

    let bad_example = suggest_related_html(
        html,
        actual.clone(),
        &SuggestRelatedRequest {
            example: ExampleTarget {
                revision: actual,
                locator: ExampleLocator::Selector("span >>>".to_owned()),
            },
            subtree_scope: None,
            bounds: SuggestRelatedBounds::default(),
        },
        &work,
    );
    assert!(matches!(
        bad_example,
        Err(SuggestRelatedError::InvalidExampleSelector { .. })
    ));
    assert_eq!(
        work.read(Row::PageParses),
        0,
        "stale/invalid suggest_related_html inputs must perform zero HTML parses"
    );
}
