//! The family's content-mode pages (spec #580): pages read in every form
//! `page.formats` gives, each with what each form holds
//! (`pages/content_modes.toml`), served under `/content-modes/` and listed
//! by `/content-modes`.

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
    markdown_full: String,
    markdown_fit: String,
    html_main: String,
    text: String,
}

pub(super) static PAGES: Collection = Collection {
    ordinal: 8,
    index: "/content-modes",
    title: "Content-mode pages",
    description: "Crawl every page the index links and return one Record per page with \
        the fields `id` (the page's path); `markdown`, the page's main content as \
        Markdown; `markdown_full`, the whole body as Markdown; `markdown_fit`, the main \
        content as Markdown without its link-dense blocks (more than half their text in \
        links), its image-only blocks and the navigation lists the page repeats; \
        `html_raw`, the page's HTML as it stands; `html_cleaned`, its HTML with what ad \
        and annoyance filter lists hide taken out; `html_main`, the main content's HTML; \
        and `text`, the main content's text. Markdown is judged by its structure, HTML \
        by the text of its blocks and text white space aside, whatever syntax writes \
        each.",
    format: Format::Markup,
    pages: LazyLock::new(|| {
        read(
            include_str!("../../pages/content_modes.toml"),
            |page: Page| ListedPage {
                path: page.path,
                moves_to: None,
                fields: Record::from([
                    ("markdown", page.markdown),
                    ("markdown_full", page.markdown_full),
                    ("markdown_fit", page.markdown_fit),
                    // No cosmetic rule matches these pages, so the cleaned HTML is unchanged.
                    ("html_raw", page.html.clone()),
                    ("html_cleaned", page.html.clone()),
                    ("html_main", page.html_main),
                    ("text", page.text),
                ]),
                html: page.html,
            },
        )
    }),
};
