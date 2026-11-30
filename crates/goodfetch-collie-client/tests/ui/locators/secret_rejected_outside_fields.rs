use goodfetch_collie_client::{Page, secret};

fn secret_rejected_outside_fields(page: &Page) {
    let _ = page.keyboard().r#type(secret("account_pw"));
    let _ = serde_json::to_value(secret("account_pw"));
}

fn main() {}
