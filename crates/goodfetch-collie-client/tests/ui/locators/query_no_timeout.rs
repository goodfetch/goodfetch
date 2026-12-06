//! Non-waiting locator queries (`is_visible`, `is_hidden`, `count`, `all`)
//! return `Query<T>` and have no `.timeout(...)` builder method in either async
//! or blocking APIs (ADR 0085).

use std::time::Duration;

fn async_query_timeouts(locator: &goodfetch_collie_client::Locator) {
    let d = Duration::from_secs(1);
    let _ = locator.is_visible().timeout(d);
    let _ = locator.is_hidden().timeout(d);
    let _ = locator.count().timeout(d);
    let _ = locator.all().timeout(d);
}

fn blocking_query_timeouts(locator: &goodfetch_collie_client::blocking::Locator) {
    let d = Duration::from_secs(1);
    let _ = locator.is_visible().timeout(d);
    let _ = locator.is_hidden().timeout(d);
    let _ = locator.count().timeout(d);
    let _ = locator.all().timeout(d);
}

fn main() {}
