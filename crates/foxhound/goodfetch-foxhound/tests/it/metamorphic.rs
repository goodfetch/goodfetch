//! Metamorphic Proving ground integration tests (`MR-6`: durability mode
//! equivalence across `fast`, `batch`, and `full`, spec `#4191` / `#4229`).
//!
//! Cost tier: `hermetic` (loopback `ProvingGround` + HTTP tier, zero browsers
//! or containers).

use std::collections::BTreeMap;

use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

use crate::code_free::crawl_read;
use crate::site::engine_on;

/// The Proving ground seed for `MR-6`.
const SEED: u64 = 4229;

/// Static Markdown task whose index links static HTML pages.
const MARKDOWN_TASK: &str = "extraction/7";

/// Strips run-dependent timestamps (`fetched_at`) and indexes records by URL
/// so durability modes can be compared deterministically.
fn normalized_by_url(records: Vec<Value>) -> BTreeMap<String, Value> {
    let mut by_url = BTreeMap::new();
    for record in records {
        let mut value = record["value"].clone();
        let url = value["url"].as_str().expect("record has url").to_owned();
        if let Some(obj) = value.as_object_mut() {
            obj.remove("fetched_at");
        }
        let prior = by_url.insert(url.clone(), value);
        assert!(prior.is_none(), "duplicate record emitted for {url}");
    }
    by_url
}

/// `MR-6`: Crawling the same static Proving ground pages under `fast`, `batch`,
/// and `full` run-state durability modes yields identical extracted Dataset
/// records, with non-vacuity checks proving multi-page non-empty output (#4229).
#[test]
fn mr6_durability_fast_batch_and_full_extract_identical_records() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let index = proving_ground.start_url(MARKDOWN_TASK).unwrap();
    let seeds = [json!({ "url": index, "label": "page" })];
    let extraction = json!({
        "formats": {
            "markdown": true,
            "text": true,
            "links": true
        }
    });

    let mut per_mode: Vec<(&str, BTreeMap<String, Value>)> = Vec::new();
    for mode in ["fast", "batch", "full"] {
        let mut engine = engine_on(&env, &proving_ground);
        let (started, records) = crawl_read(
            &mut engine,
            &proving_ground,
            (&format!("mr6-{mode}"), &seeds),
            &extraction,
            &json!({
                "fetch": { "tier": "http" },
                "crawl": { "max_depth": 1, "max_requests": 6 },
                "run_state": { "durability": mode },
            }),
        );
        assert!(started.get("error").is_none(), "{mode}: {started}");
        assert!(engine.finished());
        per_mode.push((mode, normalized_by_url(records)));
    }

    let (_, fast) = &per_mode[0];
    let (_, batch) = &per_mode[1];
    let (_, full) = &per_mode[2];

    // Non-vacuity: multiple static pages with real extracted content were compared.
    assert!(
        fast.len() >= 3,
        "non-vacuity: expected >= 3 crawled records, got {}",
        fast.len()
    );
    for (url, rec) in fast {
        assert!(
            !rec["markdown"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "non-vacuity: empty markdown for {url}"
        );
        assert!(
            !rec["text"].as_str().unwrap_or_default().trim().is_empty(),
            "non-vacuity: empty text for {url}"
        );
    }

    assert_eq!(fast, batch, "fast vs batch durability records diverged");
    assert_eq!(batch, full, "batch vs full durability records diverged");
}
