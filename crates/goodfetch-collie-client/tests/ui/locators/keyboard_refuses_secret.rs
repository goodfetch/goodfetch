//! Only `locator.fill` and `locator.press_sequentially` accept
//! `SecretPlaceholder`; raw `page.keyboard.r#type` and `insert_text` accept
//! only plain strings (ADR 0085).

use goodfetch_collie_client::secret;

fn async_keyboard_secret(page: &goodfetch_collie_client::Page) {
    let _ = page.keyboard().r#type(secret("password"));
    let _ = page.keyboard().insert_text(secret("password"));
}

fn blocking_keyboard_secret(page: &goodfetch_collie_client::blocking::Page) {
    let _ = page.keyboard().r#type(secret("password"));
    let _ = page.keyboard().insert_text(secret("password"));
}

fn main() {}
