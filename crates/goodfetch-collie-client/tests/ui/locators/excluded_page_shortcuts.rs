//! Excluded Playwright shortcuts (`page.click`, `page.fill`,
//! `page.wait_for_timeout`) do not exist on `Page` in either async or blocking
//! APIs (ADR 0085, S2).

fn async_page_shortcuts(page: &goodfetch_collie_client::Page) {
    let _ = page.click("#go");
    let _ = page.fill("#email", "a@example.com");
    let _ = page.wait_for_timeout(100);
}

fn blocking_page_shortcuts(page: &goodfetch_collie_client::blocking::Page) {
    let _ = page.click("#go");
    let _ = page.fill("#email", "a@example.com");
    let _ = page.wait_for_timeout(100);
}

fn main() {}
