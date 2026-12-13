//! Deterministic benchmark scenarios for `goodfetch-counted-work` (ADR 0071):
//! atomic row increments/reads, depth-bounded HTML parsing, and cached CSS
//! selector lookups.

use goodfetch_counted_work::{CountedWork, Row};

const SAMPLE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Counted Work Bench</title></head>
<body>
  <main>
    <article class="story">
      <h1>Benchmark Headline</h1>
      <p>Paragraph one with <a href="https://example.com/a">link A</a>.</p>
      <p>Paragraph two with <a href="https://example.com/b">link B</a>.</p>
      <p>Paragraph three with <a href="https://example.com/c">link C</a>.</p>
    </article>
  </main>
</body>
</html>"#;

const SELECTORS: [&str; 4] = [
    "article.story > p a[href]",
    "main h1",
    "a[href^=\"https://\"]",
    "article p",
];

pub(crate) fn atomic_counts(rounds: usize) -> u64 {
    let work = CountedWork::default();
    for _ in 0..rounds {
        for row in Row::ALL {
            work.count(row);
        }
    }
    let total: u64 = Row::ALL.into_iter().map(|row| work.read(row)).sum();
    assert_eq!(
        total,
        u64::try_from(rounds * Row::ALL.len()).unwrap_or(u64::MAX),
        "every counted row increment must be observed"
    );
    total
}

pub(crate) fn parse_and_select_fixture() -> CountedWork {
    let work = CountedWork::default();
    // Warm the selector cache once during setup so steady-state cache hits are
    // measured alongside depth-bounded HTML parsing.
    for selector in SELECTORS {
        let compiled = work.selector(Row::PageSelectorCompilations, selector);
        assert!(compiled.is_some(), "selector `{selector}` must compile");
    }
    work
}

#[expect(
    clippy::disallowed_methods,
    reason = "benchmark directly measures CountedWork::parse_html outside any page Shared path (ADR 0138)"
)]
pub(crate) fn parse_and_select(work: &CountedWork, repeats: usize) -> usize {
    let mut matched_nodes = 0usize;
    for _ in 0..repeats {
        let doc = work.parse_html(Row::PageParses, SAMPLE_HTML);
        for selector in SELECTORS {
            let matcher = work
                .selector(Row::PageSelectorCompilations, selector)
                .expect("invariant: warmed selector stays cached");
            matched_nodes += doc.select_matcher(&matcher).length();
        }
    }
    assert!(matched_nodes > 0, "cached selectors must match nodes");
    matched_nodes
}
