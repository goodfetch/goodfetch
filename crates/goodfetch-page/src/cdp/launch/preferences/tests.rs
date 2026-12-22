use rstest::rstest;
use serde_json::{Value, json};

use super::starting_preferences;

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

#[test]
fn a_new_profile_starts_with_pdfs_downloaded() {
    assert_eq!(
        parsed(&starting_preferences(None)),
        json!({
            "plugins": { "always_open_pdf_externally": true },
            "net": { "network_prediction_options": 2 },
            "alternate_error_pages": { "enabled": false },
        })
    );
}

#[test]
fn a_new_profile_disables_speculative_network_prediction() {
    assert_eq!(
        parsed(&starting_preferences(None))["net"]["network_prediction_options"],
        json!(2)
    );
}

#[test]
fn a_new_profile_disables_alternate_error_pages() {
    assert_eq!(
        parsed(&starting_preferences(None))["alternate_error_pages"]["enabled"],
        json!(false)
    );
}

#[test]
fn a_profile_keeps_the_preferences_it_already_has() {
    let existing = json!({
        "proxy": { "mode": "fixed_servers", "server": "http://127.0.0.1:9" },
        "plugins": { "always_open_pdf_externally": false, "plugins_list": [] },
        "net": { "network_prediction_options": 0, "http_server_properties": {} },
        "alternate_error_pages": { "enabled": true, "other": "kept" },
    })
    .to_string();

    assert_eq!(
        parsed(&starting_preferences(Some(&existing))),
        json!({
            "proxy": { "mode": "fixed_servers", "server": "http://127.0.0.1:9" },
            "plugins": { "always_open_pdf_externally": true, "plugins_list": [] },
            "net": { "network_prediction_options": 2, "http_server_properties": {} },
            "alternate_error_pages": { "enabled": false, "other": "kept" },
        })
    );
}

/// Preferences that are no JSON object, or whose `plugins`, `net`, or
/// `alternate_error_pages` is none, start again.
#[rstest]
#[case::empty("")]
#[case::cut_short("{")]
#[case::an_array("[]")]
#[case::a_boolean("true")]
#[case::plugins_no_object(r#"{"plugins":3}"#)]
#[case::net_no_object(r#"{"net":3}"#)]
#[case::alternate_error_pages_no_object(r#"{"alternate_error_pages":3}"#)]
fn preferences_that_do_not_read_start_again(#[case] existing: &str) {
    assert_eq!(
        parsed(&starting_preferences(Some(existing))),
        json!({
            "plugins": { "always_open_pdf_externally": true },
            "net": { "network_prediction_options": 2 },
            "alternate_error_pages": { "enabled": false },
        })
    );
}
