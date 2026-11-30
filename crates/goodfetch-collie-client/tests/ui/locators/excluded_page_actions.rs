use goodfetch_collie_client::Page;

fn excluded_page_methods(page: &Page) {
    let _ = page.click("#submit");
    let _ = page.fill("#name", "Goodfetch");
    let _ = page.wait_for_selector("#name");
    let _ = page.drag_and_drop("#a", "#b");
    let _ = page.wait_for_navigation();
    let _ = page.set_default_timeout(std::time::Duration::from_secs(1));
    let _ = page.bring_to_front();
}

fn main() {}
