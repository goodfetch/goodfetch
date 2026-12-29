//! Unit tests for bounded snapshot text location (`#4862`) and
//! example-based related selector suggestion (`#4863`).

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};

mod locate;
mod suggest;

#[expect(
    clippy::disallowed_methods,
    reason = "test parses fixture HTML once to construct a DocumentSnapshot"
)]
pub(super) fn parse_fixture(work: &CountedWork, html: &str) -> ParsedHtml {
    work.parse_html(Row::PageParses, html)
}
