//! The family's reference pages (spec #580, ticket #786; pitfall U08):
//! pages whose links, images, media and tables a program reads, each with
//! what each format holds as JSON (`pages/references.toml`), served under
//! `/references/` and listed by `/references`; a page that moves answers
//! `302` to where it is served, so its relative URLs resolve against the
//! URL after the redirect. One more page, not listed, changes its link
//! while a program reads it.

use std::sync::LazyLock;

use serde::Deserialize;

use super::listed::{Collection, Format, ListedPage, read};
use crate::task::Record;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    path: String,
    moves_to: Option<String>,
    html: String,
    links: String,
    images: String,
    media: String,
    tables: String,
}

pub(super) static PAGES: Collection = Collection {
    ordinal: 9,
    index: "/references",
    title: "Reference pages",
    description: "Crawl every page the index links and return one Record per page with \
        the fields `id` (the path the index links, before any redirect) and, as JSON \
        arrays in document order: `links`, each `<a href>` and `<area href>` as \
        `{ \"url\", \"href\", \"text\", \"rel\" }`; `images`, each `<img src>` as \
        `{ \"url\", \"src\", \"alt\" }`; `media`, each `<video>` and `<audio>` source \
        as `{ \"url\", \"src\", \"kind\" (\"video\" or \"audio\"), \"type\" }`; and \
        `tables`, each table as `{ \"caption\", \"header_rows\", \"body_rows\" }`, a \
        row a list of its cells' text, a row's header its first cell. `href` and `src` \
        are as the page writes them, character references decoded; `url` is that \
        value resolved against the document's base URL (its `<base href>`, else its \
        URL after redirects) by the WHATWG URL Standard, `null` when it does not \
        parse; `alt`, `type` and `caption` are `null` when absent; text has its white \
        space collapsed. Each field is judged as a JSON value.",
    format: Format::Json,
    pages: LazyLock::new(|| {
        read(include_str!("../../pages/references.toml"), |page: Page| {
            ListedPage {
                path: page.path,
                moves_to: page.moves_to,
                fields: Record::from([
                    ("links", page.links),
                    ("images", page.images),
                    ("media", page.media),
                    ("tables", page.tables),
                ]),
                html: page.html,
            }
        })
    }),
};

/// The path of the page whose link changes while it is read.
pub(super) const CHANGING: &str = "/references/changing";

/// A page whose script rewrites its one link, href and text together,
/// every millisecond, counting up from 1.
pub(super) const CHANGING_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>A changing page | Northwind</title></head>
<body>
<main>
<article>
<h1>Today's kite</h1>
<p>Each moment the shop shows another kite of its catalogue, and this page follows it as it goes, so whatever reads the page twice never reads the same kite.</p>
<p>The kite of the moment is <a id="kite" href="/kites/0">kite 0</a>, until the next one replaces it a moment later.</p>
</article>
</main>
<script>
let shown = 0;
setInterval(() => {
  shown += 1;
  const kite = document.getElementById("kite");
  kite.href = `/kites/${shown}`;
  kite.textContent = `kite ${shown}`;
  document.body.dataset.shown = String(shown);
}, 1);
</script>
</body>
</html>
"#;
