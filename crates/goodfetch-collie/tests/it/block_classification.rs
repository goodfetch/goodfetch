//! Integration tests for `browser.block_classification` on Collie's browser
//! page path (ADRs 0029, 0035, 0138; #857): off, no navigation reads the
//! document for Block markers or raises a Block cause from Block
//! classification (status-only and header-only rules skipped too), and the Run
//! reports the setting in `weakened`, warns with `block_classification_off`,
//! ends with Verdict `needs_review` naming `browser.block_classification`, and
//! records `feature_switched_off` in the Audit log.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::path::Path;

use goodfetch_protocol::audit::FEATURE_SWITCHED_OFF;
use goodfetch_protocol::page::BROWSER_BLOCK_CLASSIFICATION;
use goodfetch_protocol::run::warning::BLOCK_CLASSIFICATION_OFF;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use rstest::rstest;
use serde_json::{Map, Value, json};

use crate::endpoint::audit_entries;
use crate::page::{opened, started_with};

mod challenge_ladder;
mod paywall_redirect;

const SEED: u64 = 857;

/// Settings map with `browser.block_classification: false` and offline egress.
fn block_classification_off_settings() -> Map<String, Value> {
    Map::from_iter([
        (
            "browser".to_owned(),
            json!({ "block_classification": false }),
        ),
        ("egress".to_owned(), json!({ "offline": true })),
    ])
}

/// Lists field `field` of every object in `report[array]`.
fn string_field<'a>(report: &'a Value, array: &str, field: &str) -> Vec<&'a str> {
    report[array]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry[field].as_str())
        .collect()
}

/// Positive control: at default (`true`), `/corpus/captcha` enters the
/// Challenge ladder and raises `challenge_unsolved` with `block_cause: "captcha"`,
/// and the Run reports no weakening, no `block_classification_off` warning,
/// and Verdict `verified`.
fn assert_default_classifies_corpus(env: &TestEnv, cache: &Path, proving_ground: &ProvingGround) {
    let on_settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        ("timeout".to_owned(), json!({ "challenge_wait": 100 })),
    ]);
    let mut on_engine = started_with(env, cache, proving_ground, "block-on", &on_settings, |_| {});
    let page = opened(&on_engine.ask(2, "run.new_page", &json!({ "run_id": "block-on" }))).page_id;
    let captcha_url = proving_ground.url("5.access.test", "/corpus/captcha");
    let blocked = on_engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": captcha_url }),
    );
    assert_eq!(
        blocked["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{blocked}"
    );
    assert_eq!(
        blocked["error"]["data"]["block_cause"],
        json!("captcha"),
        "{blocked}"
    );
    assert!(
        blocked["error"]["data"]["steps"]
            .as_array()
            .is_some_and(|steps| !steps.is_empty()),
        "{blocked}"
    );
    let on_finished = on_engine.ask(4, "run.finish", &json!({ "run_id": "block-on" }));
    let _ = on_engine.finish();

    let on_report = &on_finished["result"];
    assert_eq!(on_report["verdict"], json!("verified"), "{on_report}");
    let on_weakened = string_field(on_report, "weakened", "key");
    assert!(
        !on_weakened.contains(&BROWSER_BLOCK_CLASSIFICATION.name),
        "default Run should not list `{}` in weakened: {on_weakened:?}",
        BROWSER_BLOCK_CLASSIFICATION.name
    );
    let on_warnings = string_field(on_report, "warnings", "code");
    assert!(
        !on_warnings.contains(&BLOCK_CLASSIFICATION_OFF),
        "default Run should not warn `{BLOCK_CLASSIFICATION_OFF}`: {on_report}"
    );
}

/// With `browser.block_classification: false`, navigating a Session to a
/// captured corpus page (document-marker rules on 200 and 403, header-only
/// challenge rules, and 429 rate-limit rules) raises no `blocked` error and
/// answers the page's response as served.
///
/// Covers: setting:browser.block_classification
#[rstest]
#[case::captcha_document_markers("/corpus/captcha", 200)]
#[case::cloudflare_block_body("/corpus/cloudflare-block", 403)]
#[case::interstitial_challenge_header("/corpus/interstitial", 403)]
#[case::rate_limit_status_only("/corpus/rate-limit", 429)]
fn browser_block_classification_off_raises_no_block_cause(
    #[case] path: &str,
    #[case] expected_status: u16,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let off_settings = block_classification_off_settings();
    let mut off_engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "block-off",
        &off_settings,
        |_| {},
    );
    let page =
        opened(&off_engine.ask(2, "run.new_page", &json!({ "run_id": "block-off" }))).page_id;
    let url = proving_ground.url("5.access.test", path);
    let went = off_engine.ask(3, "page.goto", &json!({ "page_id": page, "url": url }));
    let _ = off_engine.ask(4, "run.finish", &json!({ "run_id": "block-off" }));
    let _ = off_engine.finish();

    assert_eq!(
        went["result"]["response"]["status"],
        json!(expected_status),
        "{path} should answer {expected_status} without raising `blocked`: {went}"
    );
}

/// With `browser.block_classification: false`, the Run's report lists the
/// setting in `weakened`, carries warning `block_classification_off`, ends
/// with Verdict `needs_review` naming `browser.block_classification`, and
/// records `feature_switched_off` in the Audit log; at default (`true`), the
/// same corpus page raises `blocked` with no weakening.
///
/// Covers: setting:browser.block_classification
#[test]
fn browser_block_classification_off_reports_weakening_and_audit_entry() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let off_settings = block_classification_off_settings();
    let mut off_engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "block-off",
        &off_settings,
        |_| {},
    );
    let page =
        opened(&off_engine.ask(2, "run.new_page", &json!({ "run_id": "block-off" }))).page_id;
    let url = proving_ground.url("5.access.test", "/corpus/captcha");
    let went = off_engine.ask(3, "page.goto", &json!({ "page_id": page, "url": url }));
    assert_eq!(
        went["result"]["response"]["status"],
        json!(200),
        "/corpus/captcha should answer 200 without raising `blocked`: {went}"
    );
    let finished = off_engine.ask(4, "run.finish", &json!({ "run_id": "block-off" }));
    let _ = off_engine.finish();

    let report = &finished["result"];
    let weakened_keys = string_field(report, "weakened", "key");
    assert!(
        weakened_keys.contains(&BROWSER_BLOCK_CLASSIFICATION.name),
        "expected `{}` in weakened: {weakened_keys:?}",
        BROWSER_BLOCK_CLASSIFICATION.name
    );
    let warnings = string_field(report, "warnings", "code");
    assert!(
        warnings.contains(&BLOCK_CLASSIFICATION_OFF),
        "expected `{BLOCK_CLASSIFICATION_OFF}` warning in {report}"
    );
    assert_eq!(report["verdict"], json!("needs_review"), "{report}");
    assert_eq!(
        string_field(report, "verdict_reasons", "code"),
        vec![BROWSER_BLOCK_CLASSIFICATION.name],
        "verdict_reasons: {report}"
    );

    let audit = audit_entries(&env);
    let recorded: Vec<&Value> = audit
        .iter()
        .filter(|entry| {
            entry["kind"] == json!(FEATURE_SWITCHED_OFF.name)
                && entry["run_id"] == json!("block-off")
                && entry["details"]["setting"] == json!(BROWSER_BLOCK_CLASSIFICATION.name)
        })
        .collect();
    assert_eq!(recorded.len(), 1, "expected one audit entry: {audit:?}");
    assert_eq!(recorded[0]["details"]["value"], json!(false));
    assert_eq!(recorded[0]["details"]["default"], json!(true));

    assert_default_classifies_corpus(&env, &cache, &proving_ground);
}
