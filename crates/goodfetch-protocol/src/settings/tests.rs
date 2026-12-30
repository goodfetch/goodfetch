use std::collections::BTreeSet;

use crate::catalog::ValueKind;
use crate::entries::MODULES;

/// Covers: story:3-86
#[test]
fn every_key_of_the_schema_names_its_area_first() {
    let without_area: Vec<&str> = MODULES
        .iter()
        .flat_map(|entries| entries.settings)
        .filter(|setting| {
            let segments: Vec<&str> = setting.name.split('.').collect();
            // A map's entries name the next segment, as `sinks.<name>`, and
            // `hooks` is the top-level ordered list of Hook entries (ADRs
            // 0033, 0088 and 0104).
            let least = if matches!(setting.kind, ValueKind::Map(_)) || setting.name == "hooks" {
                1
            } else {
                2
            };
            // snake_case: a lowercase letter first, then lowercase letters,
            // digits and underscores, as `egress.rotation_block.ipv4`.
            segments.len() < least
                || segments.iter().any(|segment| {
                    !segment.starts_with(|first: char| first.is_ascii_lowercase())
                        || !segment.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                        })
                })
        })
        .map(|setting| setting.name)
        .collect();

    assert_eq!(without_area, Vec::<&str>::new());
}

#[test]
fn every_default_is_a_value_of_its_settings_kind() {
    let wrong: Vec<&str> = MODULES
        .iter()
        .flat_map(|entries| entries.settings)
        .filter(|setting| {
            let default = (setting.default)();
            !(default.is_null() && setting.clearable) && setting.kind.check(&default).is_err()
        })
        .map(|setting| setting.name)
        .collect();

    assert_eq!(wrong, Vec::<&str>::new());
}

#[test]
fn no_key_is_declared_twice_or_holds_another() {
    let names: BTreeSet<&str> = MODULES
        .iter()
        .flat_map(|entries| entries.settings)
        .map(|setting| setting.name)
        .collect();
    let nested: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| {
            names
                .iter()
                .any(|other| other.starts_with(&format!("{name}.")))
        })
        .collect();
    let declared = MODULES.iter().flat_map(|entries| entries.settings).count();

    assert_eq!((nested, declared), (Vec::<&str>::new(), names.len()));
}

#[test]
fn warm_up_urls_accepts_http_and_https_and_rejects_other_schemes_or_hosts() {
    use serde_json::json;

    use super::{SESSION_WARM_UP_URLS, WARM_UP_URL_SHAPE};

    let accepted = [
        "https://example.com/",
        "http://127.0.0.1:8080/warm?step=1#top",
        "http://[::1]:8080/warm",
        "https://user:pass@example.com:8443/path",
    ];
    assert!(SESSION_WARM_UP_URLS.kind.check(&json!([])).is_ok());
    assert!(SESSION_WARM_UP_URLS.kind.check(&json!(accepted)).is_ok());

    let schema = (WARM_UP_URL_SHAPE.schema)();
    #[expect(
        clippy::disallowed_methods,
        reason = "a test's own validator, on no Shared path (ADR 0140)"
    )]
    let validator = jsonschema::validator_for(&schema).expect("valid WarmUpUrl JSON Schema");
    for url in accepted {
        assert!(
            validator.is_valid(&json!(url)),
            "expected accepted URL `{url}` to satisfy WARM_UP_URL_SHAPE JSON Schema"
        );
    }
}

#[rstest::rstest]
#[case::bare_string(serde_json::json!("https://example.com/"))]
#[case::null_value(serde_json::json!(null))]
#[case::empty_url(serde_json::json!([""]))]
#[case::file_scheme(serde_json::json!(["file:///etc/passwd"]))]
#[case::javascript_scheme(serde_json::json!(["javascript:alert(1)"]))]
#[case::data_scheme(serde_json::json!(["data:text/html,hi"]))]
#[case::missing_host(serde_json::json!(["https://"]))]
#[case::empty_host_with_path(serde_json::json!(["https:///path"]))]
#[case::empty_host_with_port(serde_json::json!(["https://:8080/path"]))]
#[case::empty_host_after_userinfo(serde_json::json!(["https://user@/"]))]
#[case::empty_userinfo(serde_json::json!(["https://@example.com/"]))]
#[case::extra_at(serde_json::json!(["https://a@b@example.com/"]))]
#[case::non_numeric_port(serde_json::json!(["https://example.com:notaport/"]))]
#[case::overlong_leading_zero_port(serde_json::json!(["https://example.com:000080/"]))]
#[case::overflow_port(serde_json::json!(["https://example.com:99999/"]))]
#[case::zero_port(serde_json::json!(["https://example.com:0/"]))]
#[case::double_port(serde_json::json!(["https://example.com:80:90/"]))]
#[case::invalid_ipv6_literal(serde_json::json!(["https://[not-an-ip]/"]))]
#[case::ipv6_zone_id(serde_json::json!(["https://[::1%25eth0]/"]))]
#[case::ipv6_trailing_garbage(serde_json::json!(["https://[::1]garbage/"]))]
#[case::backslash_authority(serde_json::json!(["https://\\/"]))]
#[case::whitespace_in_url(serde_json::json!(["https://example.com/with space"]))]
#[case::newline_in_url(serde_json::json!(["https://example.com/\n"]))]
#[case::non_string_element(serde_json::json!([123]))]
fn warm_up_urls_rejects_invalid_values(#[case] invalid: serde_json::Value) {
    use super::SESSION_WARM_UP_URLS;

    assert!(
        SESSION_WARM_UP_URLS.kind.check(&invalid).is_err(),
        "expected {invalid} to be rejected"
    );
}
