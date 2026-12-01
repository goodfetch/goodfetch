//! Differential verification oracle and fuzz entry point for the streaming
//! HTML pass (ADR 0067; ADR 0138; spec `#4191` / `#4228`).

use std::borrow::Cow;

use goodfetch_counted_work::{CountedWork, Row};

use super::{Held, Query, StreamSelector, Streamed, Streaming};

/// The selectors the streaming differential oracle (proptest and cargo-fuzz)
/// compares against the parsed DOM tree.
pub(crate) const DIFF_SELECTORS: [&str; 10] = [
    "*",
    "a[href]",
    "h1",
    "[aria-controls]",
    "meta[name]",
    "body",
    "li:nth-child(2) a",
    ".nav a",
    "a[href^=\"/p\"]",
    "title",
];

/// What the parsed HTML5 tree holds of each element `selector` matches in
/// `html`, in the same shape a streaming pass returns.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: fuzz and test differential oracle comparing streaming against the tree"
)]
pub(crate) fn on_the_tree(html: &str, selector: &str) -> Vec<Streamed> {
    let work = CountedWork::default();
    let document = work.parse_html(Row::PageParses, html);
    let matcher = work
        .compile_selector(Row::PageSelectorCompilations, selector)
        .expect("invariant: differential oracle selector is valid CSS");
    let held = |node: &dom_query::NodeRef<'_>| Held {
        name: node
            .node_name()
            .map(|name| name.to_ascii_lowercase())
            .unwrap_or_default(),
        attributes: node
            .attrs()
            .iter()
            .map(|attribute| {
                (
                    attribute.name.local.to_string(),
                    attribute.value.to_string(),
                )
            })
            .collect(),
    };
    document
        .select_matcher(&matcher)
        .nodes()
        .iter()
        .map(|node| Streamed {
            held: std::iter::once(*node)
                .chain(node.ancestors_it(None))
                .filter(dom_query::NodeRef::is_element)
                .map(|element| held(&element))
                .collect(),
            text: node.text().to_string(),
        })
        .collect()
}

/// Differential fuzz entry point for the streaming HTML pass (ADR 0067;
/// ADR 0138; spec `#4191`): splits `data` into arbitrary byte-level chunk
/// boundaries and an HTML5 byte stream (both raw adversarial documents and
/// doctype-wrapped documents), asserts chunk-boundary invariance between
/// whole and chunked [`Streaming`] passes, and whenever streaming accepts the
/// document asserts exact equality against the html5ever DOM tree.
pub fn fuzz_stream_differential(data: &[u8]) {
    let (&header, rest) = data.split_first().unwrap_or((&0, &[]));
    let wrap = (header & 0x80) != 0;
    let first_mask = (header >> 4) & 0x07;
    let cut_count = usize::from(header & 0x0f).min(rest.len());
    let (cut_bytes, body_bytes) = rest.split_at(cut_count);

    let decoded = String::from_utf8_lossy(body_bytes);
    let html: Cow<'_, str> = if wrap {
        Cow::Owned(format!(
            "<!doctype html><html><head><title>Fuzz</title></head><body>{decoded}</body></html>"
        ))
    } else {
        decoded
    };

    let bytes = html.as_bytes();
    let mut cuts: Vec<usize> = cut_bytes
        .iter()
        .map(|&b| usize::from(b) % (bytes.len() + 1))
        .collect();
    cuts.sort_unstable();

    let work = CountedWork::default();
    let streaming = Streaming::new(&work);
    let selectors: Vec<StreamSelector> = DIFF_SELECTORS
        .iter()
        .map(|selector| {
            StreamSelector::of(selector, &work)
                .expect("invariant: DIFF_SELECTORS are valid lol_html selectors")
        })
        .collect();
    let queries: Vec<Query<'_>> = selectors
        .iter()
        .enumerate()
        .map(|(at, selector)| Query {
            selector,
            first: ((first_mask >> (at % 3)) & 1) == 1,
        })
        .collect();

    let whole = streaming.read(&html, &queries);
    let mut pass = streaming.start(&queries);
    let mut from = 0;
    for &cut in cuts.iter().chain([&bytes.len()]) {
        pass.write(&bytes[from..cut]);
        from = cut;
    }
    let chunked = pass.end();
    assert_eq!(
        chunked, whole,
        "chunked streaming pass diverged from whole pass on cuts {cuts:?}"
    );

    if let Some(results) = whole {
        for ((&selector, query), streamed_matches) in
            DIFF_SELECTORS.iter().zip(&queries).zip(results)
        {
            let mut tree = on_the_tree(&html, selector);
            if query.first {
                tree.truncate(1);
            }
            assert_eq!(
                streamed_matches, tree,
                "streaming pass diverged from parsed tree for selector `{selector}` (first={})",
                query.first
            );
        }
    }
}
