//! `page.wait_for_timeout`, `page.off`, and `page.once` do not compile on
//! `Page` or `blocking::Page` (ADRs 0080 and 0081; issue 1299).

fn async_waiters_disallowed(page: &goodfetch_collie_client::Page) {
    let _ = page.wait_for_timeout(100);
    let _ = page.off("console", || ());
    let _ = page.once("console", || ());
}

fn blocking_waiters_disallowed(page: &goodfetch_collie_client::blocking::Page) {
    let _ = page.wait_for_timeout(100);
    let _ = page.off("console", || ());
    let _ = page.once("console", || ());
}

fn main() {}
