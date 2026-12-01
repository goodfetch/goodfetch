//! Metamorphic Proving ground integration test (`MR-8`: HTTP vs Browser tier
//! extraction equivalence on static HTML, spec `#4191` / `#4229`).
//!
//! Cost tier: `browser` (launches pinned Chrome for Testing against the local
//! `ProvingGround`).

use std::collections::BTreeMap;
use std::time::Duration;

use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, browser_cache};
use serde_json::{Value, json};

use crate::attached_with;
use crate::code_free::crawl_read;

/// The Proving ground seed for `MR-8`.
const SEED: u64 = 4230;

/// Static corpus host with zero JavaScript mutation (`/corpus`, `/corpus/article`).
const HOST: &str = "access.test";

/// Strips run-dependent timestamps (`fetched_at`) and indexes records by URL.
fn normalized_by_url(records: Vec<Value>) -> BTreeMap<String, Value> {
    let mut by_url = BTreeMap::new();
    for record in records {
        let mut value = record["value"].clone();
        let url = value["url"].as_str().expect("record has url").to_owned();
        if let Some(obj) = value.as_object_mut() {
            obj.remove("fetched_at");
        }
        by_url.insert(url, value);
    }
    by_url
}

/// `MR-8`: Crawling static HTML pages on the Proving ground with `fetch.tier =
/// "http"` vs `fetch.tier = "browser"` produces identical extracted title,
/// markdown, text, links, and metadata, with explicit non-vacuity checks (#4229).
#[test]
fn mr8_http_and_browser_tiers_extract_identical_static_html() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let seeds = [
        json!({ "url": proving_ground.url(HOST, "/corpus"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/corpus/article"), "label": "page" }),
    ];
    let extraction = json!({
        "follow": "none",
        "formats": {
            "markdown": true,
            "text": true,
            "links": true,
            "metadata": true,
        }
    });

    let run_tier = |tier: &str| {
        let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |cmd| {
            cmd.env(BROWSERS_PATH_VARIABLE, &cache);
        });
        let (started, records) = crawl_read(
            &mut engine,
            &proving_ground,
            (&format!("mr8-{tier}"), &seeds),
            &extraction,
            &json!({ "fetch": { "tier": tier } }),
        );
        assert!(started.get("error").is_none(), "{tier}: {started}");
        assert!(engine.finished());
        normalized_by_url(records)
    };

    let http_records = run_tier("http");
    let browser_records = run_tier("browser");

    // Non-vacuity: both static pages produced rich extracted content and links.
    assert_eq!(http_records.len(), 2);
    let corpus_url = proving_ground.url(HOST, "/corpus");
    let article_url = proving_ground.url(HOST, "/corpus/article");
    assert!(
        !http_records[&corpus_url]["links"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "non-vacuity: /corpus should yield extracted links"
    );
    assert!(
        http_records[&article_url]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("ordinary article"),
        "non-vacuity: /corpus/article should contain article text, got: {}",
        http_records[&article_url]
    );

    assert_eq!(
        http_records, browser_records,
        "HTTP and Browser tiers diverged on static HTML extraction"
    );
}
