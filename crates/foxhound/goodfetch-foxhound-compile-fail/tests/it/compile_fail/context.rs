//! `CrawlContext` exclusions the compiler enforces (ADR 0093): the context
//! offers no `log`, `session`, `send_request`, selector API or
//! `extend_timeout` on either async `CrawlContext` or `blocking::CrawlContext`.
//!
//! Covers: story:11-1032

#[test]
fn crawl_context_excludes_log_session_send_request_selectors_and_extend_timeout() {
    trybuild::TestCases::new().compile_fail("tests/ui/context/*.rs");
}
