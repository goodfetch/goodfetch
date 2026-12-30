//! Fixed sleeps (`page.wait_for_timeout`) and Playwright's `page.off`/`page.once`
//! do not compile in either async or blocking APIs (ADRs 0080 and 0081).
//! Covers: story:11-177

#[test]
fn wait_for_timeout_and_off_once_do_not_compile() {
    trybuild::TestCases::new().compile_fail("tests/ui/waiters/*.rs");
}
