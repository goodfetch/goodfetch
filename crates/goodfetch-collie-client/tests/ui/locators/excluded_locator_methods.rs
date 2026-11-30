use goodfetch_collie_client::Locator;

fn excluded_locator_methods(locator: &Locator) {
    let _ = locator.r#type("hello");
    let _ = locator.page();
    let _ = locator.highlight();
    let _ = locator.describe("button");
}

fn main() {}
