//! Excluded Playwright calls, non-waiting query timeouts, and `SecretPlaceholder`
//! placement rules fail to compile in Rust (ADRs 0085 and 0092; issue #1237).
//!
//! Covers: story:11-78, story:11-80

#[test]
fn excluded_playwright_calls_query_timeouts_and_secret_placement_fail_compile() {
    trybuild::TestCases::new().compile_fail("tests/ui/locators/*.rs");
}
