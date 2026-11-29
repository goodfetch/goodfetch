//! `ParsedHtml` is a newtype over `dom_query::Document` with no `From`
//! implementation and no `fragment` constructor, so callers outside
//! `goodfetch-counted-work` cannot parse HTML uncounted (ADR 0138).
//! Each case in `tests/ui/parsed_html` must fail to compile, with the
//! error its `.stderr` file holds.

#[test]
fn parsed_html_cannot_be_constructed_from_text_outside_counted_work() {
    trybuild::TestCases::new().compile_fail("tests/ui/parsed_html/*.rs");
}
