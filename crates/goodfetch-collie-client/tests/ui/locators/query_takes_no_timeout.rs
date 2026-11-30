use std::time::Duration;

use goodfetch_collie_client::Locator;

fn queries_take_no_timeout(locator: &Locator) {
    let _ = locator.is_visible().timeout(Duration::from_secs(1));
    let _ = locator.is_hidden().timeout(Duration::from_secs(1));
    let _ = locator.count().timeout(Duration::from_secs(1));
    let _ = locator.all().timeout(Duration::from_secs(1));
}

fn main() {}
