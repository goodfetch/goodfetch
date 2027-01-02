//! The family's Markdown pages (ADR 0007): the lab's 30 hand-written
//! fixtures and a page with no main content, each with the Markdown its
//! main content is (`pages/markdown.toml`), served under `/markdown/` and
//! listed by `/markdown`.

use std::sync::LazyLock;

use serde::Deserialize;

use super::listed::{Collection, Format, ListedPage, read};
use crate::task::Record;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    path: String,
    html: String,
    markdown: String,
}

pub(super) static PAGES: Collection = Collection {
    ordinal: 7,
    index: "/markdown",
    title: "Markdown pages",
    description: "Crawl every page the index links and return one Record per page with the \
        fields `id` (the page's path) and `markdown`, the page's main content as \
        Markdown: empty for a page with no main content. Markdown is judged by its \
        structure (headings, paragraphs, list items, table cells, code blocks and \
        links), whatever syntax writes it.",
    format: Format::Markup,
    pages: LazyLock::new(|| {
        read(include_str!("../../pages/markdown.toml"), |page: Page| {
            ListedPage {
                path: page.path,
                moves_to: None,
                fields: Record::from([("markdown", page.markdown)]),
                html: page.html,
            }
        })
    }),
};
