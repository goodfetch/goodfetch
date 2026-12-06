//! Locator type-level guarantees (ADR 0085): no `page.click`/`page.fill`/
//! `page.wait_for_timeout` shortcuts, instant queries (`is_visible`,
//! `is_hidden`, `count`, `all`) return `Query<T>` without `.timeout(...)`, and
//! raw keyboard input refuses `SecretPlaceholder`. Each case in
//! `tests/ui/locators` must fail to compile with the error its `.stderr` holds.
//! Covers: story:11-78, story:11-79, story:11-80

#[test]
fn excluded_playwright_shortcuts_query_timeouts_and_keyboard_secrets_do_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/ui/locators/*.rs");
}
