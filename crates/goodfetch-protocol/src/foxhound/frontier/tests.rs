use rstest::rstest;
use serde_json::json;

use super::{
    Enqueued, HttpBody, HttpBodyInvalid, HttpMethod, HttpMethodInvalid, LINK_PATTERN_SHAPE,
    LinkPattern, NotAddedReason, PathBudget,
};
use crate::page::route::UrlMatcher;

/// Fetch's normalization: the six methods it knows uppercased, any other
/// kept as written, since methods are case-sensitive.
#[rstest]
#[case::get_in_lowercase("get", "GET")]
#[case::post_in_mixed_case("Post", "POST")]
#[case::options_in_lowercase("options", "OPTIONS")]
#[case::patch_kept("PATCH", "PATCH")]
#[case::patch_in_lowercase_kept("patch", "patch")]
#[case::an_extension_method("PROPFIND", "PROPFIND")]
fn a_method_reads_as_fetch_normalizes_it(#[case] text: &str, #[case] expected: &str) {
    assert_eq!(
        HttpMethod::parse(text).map(|method| method.as_str().to_owned()),
        Ok(expected.to_owned())
    );
}

#[rstest]
#[case::empty("", HttpMethodInvalid::NotAToken)]
#[case::a_space("GE T", HttpMethodInvalid::NotAToken)]
#[case::a_separator("GET/1", HttpMethodInvalid::NotAToken)]
#[case::non_ascii("GÉT", HttpMethodInvalid::NotAToken)]
#[case::connect("CONNECT", HttpMethodInvalid::Forbidden)]
#[case::trace_in_lowercase("trace", HttpMethodInvalid::Forbidden)]
#[case::track("Track", HttpMethodInvalid::Forbidden)]
fn a_method_that_is_no_token_or_that_fetch_forbids_is_refused(
    #[case] text: &str,
    #[case] expected: HttpMethodInvalid,
) {
    assert_eq!(HttpMethod::parse(text), Err(expected));
}

#[rstest]
#[case::text("aGk=", b"hi".as_slice())]
#[case::empty("", b"".as_slice())]
#[case::bytes_that_are_no_utf_8("//79", [0xff, 0xfe, 0xfd].as_slice())]
fn a_body_reads_from_base64(#[case] text: &str, #[case] expected: &[u8]) {
    assert_eq!(
        HttpBody::from_base64(text).map(|body| body.bytes().to_vec()),
        Ok(expected.to_vec())
    );
}

#[rstest]
#[case::not_base64("hi!")]
#[case::without_padding("aGk")]
fn a_body_that_is_no_base64_is_refused(#[case] text: &str) {
    assert_eq!(HttpBody::from_base64(text), Err(HttpBodyInvalid));
}

/// A reason a newer engine gives keeps its enqueue's answer a refusal,
/// written back as it was received (ADR 0079).
#[test]
fn a_refusal_this_reader_does_not_know_the_reason_of_is_kept() {
    let sent =
        json!({ "kind": "not_added", "reason": "a_newer_reason", "url": "https://shop.test/" });

    let answer: Enqueued = serde_json::from_value(sent.clone()).expect("it reads");

    let Enqueued::NotAdded { reason, .. } = &answer else {
        panic!("expected a refusal, got {answer:?}");
    };
    assert_eq!(
        (
            matches!(reason, NotAddedReason::Unknown(_)),
            serde_json::to_value(&answer).expect("it writes")
        ),
        (true, sent)
    );
}

#[rstest]
#[case::glob_string(json!("**/products/**"), LinkPattern::glob("**/products/**"))]
#[case::tagged_glob(
    json!({ "kind": "glob", "pattern": "**/about" }),
    LinkPattern::Matcher(UrlMatcher::Glob { pattern: "**/about".to_owned() })
)]
#[case::tagged_regex(
    json!({ "kind": "regex", "pattern": "/items/\\d+" }),
    LinkPattern::regex("/items/\\d+")
)]
fn link_pattern_round_trips_wire_forms(
    #[case] wire: serde_json::Value,
    #[case] expected: LinkPattern,
) {
    assert!((LINK_PATTERN_SHAPE.check)(&wire).is_ok());
    let parsed = LinkPattern::read(&wire).expect("valid LinkPattern");
    assert_eq!(parsed, expected);
    assert_eq!(serde_json::to_value(&parsed).expect("encodes"), wire);
}

#[rstest]
#[case::unknown_kind(json!({ "kind": "predicate", "pattern": "x" }))]
#[case::extra_field(json!({ "kind": "regex", "pattern": "x", "flags": "i" }))]
#[case::number(json!(42))]
fn link_pattern_rejects_invalid_shapes(#[case] invalid: serde_json::Value) {
    assert!(LinkPattern::read(&invalid).is_err());
    assert!((LINK_PATTERN_SHAPE.check)(&invalid).is_err());
}

#[test]
fn link_pattern_storage_key_round_trips_globs_and_regexes() {
    let glob = LinkPattern::glob("/shop?*");
    assert_eq!(glob.storage_key(), "/shop?*");
    assert_eq!(LinkPattern::from_storage_key(&glob.storage_key()), glob);
    assert_eq!(glob.display_text(), "/shop?*");

    let brace_glob = LinkPattern::glob("{a,b}/shop");
    assert_eq!(brace_glob.storage_key(), "{a,b}/shop");
    assert_eq!(
        LinkPattern::from_storage_key(&brace_glob.storage_key()),
        brace_glob
    );

    let regex = LinkPattern::regex("^/shop\\?.*");
    assert_eq!(
        regex.storage_key(),
        r#"{"kind":"regex","pattern":"^/shop\\?.*"}"#
    );
    assert_eq!(LinkPattern::from_storage_key(&regex.storage_key()), regex);
    assert_eq!(regex.display_text(), "regex:^/shop\\?.*");

    let json_shaped_regex_glob = LinkPattern::glob(r#"{"kind":"regex","pattern":"/shop"}"#);
    let shop_regex = LinkPattern::regex("/shop");
    assert_ne!(
        json_shaped_regex_glob.storage_key(),
        shop_regex.storage_key()
    );
    assert_eq!(
        LinkPattern::from_storage_key(&json_shaped_regex_glob.storage_key()),
        json_shaped_regex_glob
    );
    assert_eq!(
        LinkPattern::from_storage_key(&json_shaped_regex_glob.storage_key()).display_text(),
        r#"{"kind":"regex","pattern":"/shop"}"#
    );

    let json_shaped_glob_glob = LinkPattern::glob(r#"{"kind":"glob","pattern":"/shop"}"#);
    assert_ne!(
        json_shaped_glob_glob.storage_key(),
        LinkPattern::glob("/shop").storage_key()
    );
    assert_eq!(
        LinkPattern::from_storage_key(&json_shaped_glob_glob.storage_key()),
        json_shaped_glob_glob
    );
}

#[test]
fn path_budget_reads_both_glob_and_regex_patterns() {
    let glob = PathBudget::read(&json!({ "pattern": "/shop?*", "max_requests": 20 }))
        .expect("glob path budget");
    assert_eq!(
        glob,
        PathBudget {
            pattern: LinkPattern::glob("/shop?*"),
            max_requests: 20,
        }
    );

    let regex = PathBudget::read(
        &json!({ "pattern": { "kind": "regex", "pattern": "^/shop\\?" }, "max_requests": 10 }),
    )
    .expect("regex path budget");
    assert_eq!(
        regex,
        PathBudget {
            pattern: LinkPattern::regex("^/shop\\?"),
            max_requests: 10,
        }
    );
}
