//! The weighing over pairs of staged runs (spec #579's Testing Decisions).
//!
//! Covers: story:5-114, story:5-116

use std::collections::BTreeSet;

use goodfetch_protocol::foxhound::crawl::PushedRecord;
use goodfetch_protocol::foxhound::dataset::RecordData;
use rstest::rstest;
use serde_json::{Value, json};

use super::{StagedRun, canonical_record, weigh};

const PAGE: &str = "http://tiers.test/products/1";

fn records(data: &[Value]) -> Vec<PushedRecord> {
    data.iter()
        .map(|data| PushedRecord {
            dataset: "pages".to_owned(),
            data: RecordData::of(data).unwrap(),
        })
        .collect()
}

fn identities(identities: &[&str]) -> BTreeSet<String> {
    identities
        .iter()
        .map(|identity| (*identity).to_owned())
        .collect()
}

/// Whether a cheaper run that staged `cheaper` and a browser run that
/// staged `browser`, each with no enqueue, on one URL in one encoding,
/// match.
fn records_match(cheaper: &[Value], browser: &[Value], removed: &[&str]) -> bool {
    let (cheaper, browser) = (records(cheaper), records(browser));
    let none = BTreeSet::new();
    weigh(
        &StagedRun {
            pushed: &cheaper,
            answered: &[],
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &StagedRun {
            pushed: &browser,
            answered: &[],
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &identities(removed),
    )
}

/// Records are compared as multisets of canonical JSON after NFC and
/// whitespace normalization of every string, the fields the removal took
/// out of the cheaper run's content left out.
#[rstest]
#[case::the_same_records_in_another_order(
    &[json!({ "n": 1 }), json!({ "n": 2 })], &[json!({ "n": 2 }), json!({ "n": 1 })], &[], true
)]
#[case::strings_that_differ_only_in_whitespace(
    &[json!({ "title": "  Bench\n\t chair " })], &[json!({ "title": "Bench chair" })], &[], true
)]
#[case::strings_that_differ_only_in_unicode_composition(
    &[json!({ "title": "Cafe\u{301}" })], &[json!({ "title": "Caf\u{e9}" })], &[], true
)]
#[case::keys_in_another_order_nested(
    &[json!({ "a": { "x": 1, "y": [ " b " ] }, "b": 2 })],
    &[json!({ "b": 2, "a": { "y": [ "b" ], "x": 1 } })],
    &[],
    true
)]
#[case::strings_that_differ_in_their_words(
    &[json!({ "title": "Bench" })], &[json!({ "title": "Bench chair" })], &[], false
)]
#[case::a_record_twice_against_two_records(
    &[json!({ "n": 1 }), json!({ "n": 1 })], &[json!({ "n": 1 }), json!({ "n": 2 })], &[], false
)]
#[case::one_record_fewer(&[json!({ "n": 1 })], &[json!({ "n": 1 }), json!({ "n": 1 })], &[], false)]
#[case::a_number_against_its_text(&[json!({ "n": 1 })], &[json!({ "n": "1" })], &[], false)]
#[case::a_field_the_removal_took_out_of_the_cheaper_run(
    &[json!({ "title": "Bench", "teaser": "Ad: buy now" })],
    &[json!({ "title": "Bench" })],
    &["teaser"],
    true
)]
#[case::a_field_no_removal_names(
    &[json!({ "title": "Bench", "teaser": "Ad: buy now" })], &[json!({ "title": "Bench" })], &[], false
)]
#[case::nothing_staged_on_either(&[], &[], &[], true)]
fn records_match_as_multisets_of_normalized_canonical_json(
    #[case] cheaper: &[Value],
    #[case] browser: &[Value],
    #[case] removed: &[&str],
    #[case] matched: bool,
) {
    assert_eq!(records_match(cheaper, browser, removed), matched);
}

/// Enqueues are compared as sets of Frontier identities: a listing whose
/// cheaper run found none of its links never matches the browser's.
#[rstest]
#[case::the_same_requests(&["GET http://tiers.test/a", "GET http://tiers.test/b"], &["GET http://tiers.test/b", "GET http://tiers.test/a"], true)]
#[case::no_request_where_the_browser_staged_some(&[], &["GET http://tiers.test/a"], false)]
#[case::another_body_hash(&["POST http://tiers.test/a 00"], &["POST http://tiers.test/a 01"], false)]
#[case::another_method(&["GET http://tiers.test/a"], &["HEAD http://tiers.test/a"], false)]
fn enqueues_match_as_sets_of_frontier_identities(
    #[case] cheaper: &[&str],
    #[case] browser: &[&str],
    #[case] matched: bool,
) {
    let (cheaper, browser) = (identities(cheaper), identities(browser));
    let staged = |enqueues| StagedRun {
        pushed: &[],
        answered: &[],
        enqueues,
        ended_at: Some(PAGE),
        encoding: None,
    };
    assert_eq!(
        weigh(&staged(&cheaper), &staged(&browser), &BTreeSet::new()),
        matched
    );
}

/// A browser run that ended on another URL (a script redirect, ADR 0118)
/// or read its document in another `document.characterSet` (ADR 0119)
/// never matches, whatever the Records; URLs compare by their Frontier
/// key, encodings without regard to case, and a run that names neither
/// leaves the Records to decide.
///
/// Covers: story:5-117
#[rstest]
#[case::one_url_one_encoding(Some(PAGE), Some("UTF-8"), Some(PAGE), Some("utf-8"), true)]
#[case::another_url(Some(PAGE), None, Some("http://tiers.test/products/2"), None, false)]
#[case::the_same_url_keyed(Some("http://TIERS.test:80/products/1"), None, Some(PAGE), None, true)]
#[case::another_encoding(Some(PAGE), Some("UTF-8"), Some(PAGE), Some("windows-1252"), false)]
#[case::a_browser_that_names_neither(Some(PAGE), Some("EUC-KR"), None, None, true)]
fn a_browser_run_on_another_url_or_in_another_encoding_never_matches(
    #[case] cheaper_url: Option<&str>,
    #[case] cheaper_encoding: Option<&str>,
    #[case] browser_url: Option<&str>,
    #[case] browser_encoding: Option<&str>,
    #[case] matched: bool,
) {
    let same = records(&[json!({ "n": 1 })]);
    let none = BTreeSet::new();
    let staged = |ended_at, encoding| StagedRun {
        pushed: &same,
        answered: &[],
        enqueues: &none,
        ended_at,
        encoding,
    };
    assert_eq!(
        weigh(
            &staged(cheaper_url, cheaper_encoding),
            &staged(browser_url, browser_encoding),
            &BTreeSet::new()
        ),
        matched
    );
}

/// Pushed and answered Records combine as one multiset without copying them
/// into a combined vector (issue 1637).
#[test]
fn pushed_and_answered_records_combine_as_one_multiset() {
    let pushed = records(&[json!({ "n": 1 })]);
    let answered = records(&[json!({ "n": 2 })]);
    let combined = records(&[json!({ "n": 2 }), json!({ "n": 1 })]);
    let none = BTreeSet::new();
    assert!(weigh(
        &StagedRun {
            pushed: &pushed,
            answered: &answered,
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &StagedRun {
            pushed: &[],
            answered: &combined,
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &none,
    ));
}

/// Reference canonicalization built through `serde_json::Value` and
/// `serde_json_canonicalizer::to_string`, used only in tests to verify the
/// streaming zero-copy canonicalizer matches RFC 8785 byte-for-byte.
fn reference_canonical(record: &PushedRecord, removed: &BTreeSet<String>) -> String {
    fn normalize_str(text: &str) -> String {
        let composed = icu_normalizer::ComposingNormalizerBorrowed::new_nfc().normalize(text);
        composed.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    fn normalize_value(value: Value) -> Value {
        match value {
            Value::String(text) => Value::String(normalize_str(&text)),
            Value::Array(items) => Value::Array(items.into_iter().map(normalize_value).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(name, value)| (normalize_str(&name), normalize_value(value)))
                    .collect(),
            ),
            other => other,
        }
    }

    let mut data = record.data.value();
    if let Value::Object(fields) = &mut data {
        fields.retain(|name, _| !removed.contains(name));
    }
    let normalized = json!({
        "dataset": record.dataset,
        "data": normalize_value(data),
    });
    serde_json_canonicalizer::to_string(&normalized).unwrap()
}

/// Streaming zero-copy canonicalization matches the `Value` + RFC 8785
/// reference byte-for-byte across UTF-16 key ordering (supplementary vs
/// Private Use Area), numbers (`-0.0`, integer floats, scientific notation,
/// 64-bit bounds), escapes, Unicode NFC/whitespace normalization, top-level
/// vs nested removed fields, non-object data, and datasets (issue 2384).
#[rstest]
#[case::utf16_surrogate_sorts_before_bmp_private_use(
    "pages",
    r#"{"\uE000":1,"😀":2,"a":3}"#,
    &[]
)]
#[case::numbers_and_primitives(
    "pages",
    r#"{"zero":0,"neg_zero":-0.0,"int_float":1.0,"big":1e21,"small":1e-7,"min_i64":-9223372036854775808,"max_u64":18446744073709551615,"flag":true,"none":null}"#,
    &[]
)]
#[case::escapes_whitespace_and_nfc_keys_and_values(
    "items",
    "{\"  Cafe\\u0301\\t \":\"\\n Bench\\u000B\\u00A0chair \\\"quoted\\\"\\\\\",\"arr\":[\"  a  b  \",{\"\\u0008\":\"x\"}]}",
    &[]
)]
#[case::removed_drops_only_top_level_field(
    "pages",
    r#"{"teaser":"Ad","title":"Bench","nested":{"teaser":"Keep me"}}"#,
    &["teaser"]
)]
#[case::non_object_data_with_removed_set(
    "pages",
    r#"["  a  ", 1.0, {"k": "v"}]"#,
    &["teaser"]
)]
fn streaming_canonical_matches_rfc8785_reference(
    #[case] dataset: &str,
    #[case] raw_json: &str,
    #[case] removed: &[&str],
) {
    let record = PushedRecord {
        dataset: dataset.to_owned(),
        data: serde_json::from_str(raw_json).unwrap(),
    };
    let removed = identities(removed);
    let actual = String::from_utf8(canonical_record(&record, &removed)).unwrap();
    let expected = reference_canonical(&record, &removed);
    assert_eq!(actual, expected);
}

/// Deeply nested Records past `serde_json`'s default 128-level recursion
/// limit canonicalize and weigh without error (issue 2394, issue 2384).
#[test]
fn deeply_nested_records_weigh_without_recursion_limit_failure() {
    let depth = 160;
    let mut raw_a = String::new();
    let mut raw_b = String::new();
    for _ in 0..depth {
        raw_a.push_str(r#"{"a":"#);
        raw_b.push_str(r#"{"a":"#);
    }
    raw_a.push_str(r#""  Cafe\u0301  ""#);
    raw_b.push_str("\"Caf\u{e9}\"");
    for _ in 0..depth {
        raw_a.push('}');
        raw_b.push('}');
    }
    let parse_deep = |raw: &str| {
        let mut de = serde_json::Deserializer::from_str(raw);
        de.disable_recursion_limit();
        <RecordData as serde::Deserialize>::deserialize(&mut de).unwrap()
    };
    let rec_a = [PushedRecord {
        dataset: "pages".to_owned(),
        data: parse_deep(&raw_a),
    }];
    let rec_b = [PushedRecord {
        dataset: "pages".to_owned(),
        data: parse_deep(&raw_b),
    }];
    let none = BTreeSet::new();
    assert!(weigh(
        &StagedRun {
            pushed: &rec_a,
            answered: &[],
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &StagedRun {
            pushed: &rec_b,
            answered: &[],
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &none,
    ));
}

/// Records with identical data pushed to different Datasets do not match.
#[test]
fn records_in_different_datasets_do_not_match() {
    let a = [PushedRecord {
        dataset: "pages".to_owned(),
        data: RecordData::of(&json!({ "title": "Bench" })).unwrap(),
    }];
    let b = [PushedRecord {
        dataset: "items".to_owned(),
        data: RecordData::of(&json!({ "title": "Bench" })).unwrap(),
    }];
    let none = BTreeSet::new();
    assert!(!weigh(
        &StagedRun {
            pushed: &a,
            answered: &[],
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &StagedRun {
            pushed: &b,
            answered: &[],
            enqueues: &none,
            ended_at: Some(PAGE),
            encoding: Some("UTF-8"),
        },
        &none,
    ));
}

/// Distinct raw keys that normalize to the same string deduplicate cleanly
/// without emitting duplicate object keys.
#[test]
fn duplicate_normalized_keys_keep_the_last_value() {
    let record = PushedRecord {
        dataset: "pages".to_owned(),
        data: serde_json::from_str(r#"{"  a ": 1, "a": 2}"#).unwrap(),
    };
    let actual = String::from_utf8(canonical_record(&record, &BTreeSet::new())).unwrap();
    assert_eq!(actual, r#"{"data":{"a":2},"dataset":"pages"}"#);
}
