//! The family's structured pages (spec #580, ticket #787): pages whose
//! metadata and contacts a program reads, each with what each format holds
//! as JSON (`pages/structured.toml`), served under `/structured/` and
//! listed by `/structured`.

use std::sync::LazyLock;

use serde::Deserialize;

use super::listed::{Collection, Format, ListedPage, read};
use crate::task::Record;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    path: String,
    html: String,
    metadata: String,
    contacts: String,
}

pub(super) static PAGES: Collection = Collection {
    ordinal: 10,
    index: "/structured",
    title: "Structured pages",
    description: "Crawl every page the index links and return one Record per page with \
        the fields `id` (the path the index links) and, as JSON objects: `metadata`, \
        `{ \"title\", \"description\", \"canonical\", \"lang\", \"open_graph\", \
        \"twitter\", \"json_ld\", \"microdata\", \"meta\" }`, the first `<title>`'s \
        text, the `description` meta tag, the canonical link resolved, the root's \
        `lang` (each `null` when absent), the Open Graph and Twitter meta tags as \
        `{ \"property\", \"content\" }` in document order, each JSON-LD block as JSON, \
        each top-level microdata item as `{ \"type\", \"id\", \"properties\" }` by the \
        HTML Standard's JSON conversion, and every named meta tag neither Open Graph's nor Twitter's, by its name in lower case; and \
        `contacts`, `{ \"emails\", \"phones\", \"social\" }`, each value once with the \
        text it was read from (its link's text, else the value as written): e-mail \
        addresses from `mailto:` links and text, telephone numbers from `tel:` links \
        and text with `e164` only when the number carries its country code or the \
        page's language tag has a region (a national number in text with neither is \
        no number), and social profiles with their `network`. Each field is judged as \
        a JSON value.",
    format: Format::Json,
    pages: LazyLock::new(|| {
        read(include_str!("../../pages/structured.toml"), |page: Page| {
            ListedPage {
                path: page.path,
                moves_to: None,
                fields: Record::from([("metadata", page.metadata), ("contacts", page.contacts)]),
                html: page.html,
            }
        })
    }),
};
