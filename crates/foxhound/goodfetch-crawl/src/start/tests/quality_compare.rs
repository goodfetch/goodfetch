//! Bounded field-coverage and error-history comparison tests (`run.compare_quality`,
//! spec #4752, issue #4849).

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::foxhound::report::{CountOf, RequestCounts};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Reply, crawl_on, default_dependencies, engine_with};

async fn run_records_crawl(
    client: &mut super::Client,
    run_id: &str,
    records: Vec<Value>,
    extra_settings: Option<Value>,
) {
    let urls: Vec<Value> = (0..records.len())
        .map(|i| json!({ "url": format!("https://shop.test/p/{i}"), "label": "page" }))
        .collect();
    let mut settings = json!({ "politeness": { "domain": { "delay": 0 } } });
    if let Some(Value::Object(extra)) = extra_settings {
        for (k, v) in extra {
            settings[k] = v;
        }
    }
    let started = client
        .call(
            "crawl.start",
            json!({
                "run_id": run_id,
                "seeds": urls,
                "labels": { "page": {} },
                "datasets": [{ "name": "pages" }],
                "settings": settings,
            }),
            &mut |_| Reply::Silent,
        )
        .await;
    assert!(started["error"].is_null(), "start {run_id}: {started}");
    let mut idx = 0_usize;
    let finished = client
        .call("run.finish", json!({ "run_id": run_id }), &mut |_| {
            let rec = records.get(idx).cloned();
            idx += 1;
            match rec {
                Some(r) if !r.is_null() => Reply::Records(vec![r]),
                _ => Reply::Records(Vec::new()),
            }
        })
        .await;
    assert!(finished["error"].is_null(), "finish {run_id}: {finished}");
}

/// Disabled mode performs zero reads; invalid window, `sample_size=0`, and
/// out-of-range basis points are refused before reading any Run.
#[test]
fn disabled_performs_zero_reads_and_invalid_params_are_refused() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_| Page::html("<html><body>ok</body></html>"));
    let engine = engine_with(site.tiers());

    let (disabled, bad_win, bad_sample, bad_bps) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let disabled = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "nonexistent-run",
                        "history_run_ids": ["also-missing"],
                        "disabled": true,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let bad_win = client
                .call(
                    "run.compare_quality",
                    json!({ "run_id": "any", "window": 51 }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let bad_sample = client
                .call(
                    "run.compare_quality",
                    json!({ "run_id": "any", "sample_size": 0 }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let bad_bps = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "any",
                        "thresholds": { "min_field_coverage_bps": 10_001 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (disabled, bad_win, bad_sample, bad_bps)
        },
    )
    .0;

    assert_eq!(
        disabled["result"]["status"],
        json!("disabled"),
        "{disabled}"
    );
    assert_eq!(
        disabled["result"]["reads_performed"],
        json!(0),
        "{disabled}"
    );
    assert_eq!(bad_win["error"]["code"], json!(-32602), "{bad_win}");
    assert_eq!(bad_sample["error"]["code"], json!(-32602), "{bad_sample}");
    assert_eq!(bad_bps["error"]["code"], json!(-32602), "{bad_bps}");
}

/// Complete population vs sample (warn-only), disappearing field vs wrong-but-present
/// value on the same job size, and deterministic just-below / at / above boundary checks.
#[test]
fn population_vs_sample_disappearing_vs_wrong_present_and_boundaries() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_| Page::html("<html><body>ok</body></html>"));
    let engine = engine_with(site.tiers());

    let (complete_drop, sample_drop, wrong_present, below, at_bound, above) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            // Baseline Run: 4 records, all have title & price.
            run_records_crawl(
                client,
                "hist-1",
                vec![
                    json!({ "title": "A", "price": 10 }),
                    json!({ "title": "B", "price": 20 }),
                    json!({ "title": "C", "price": 30 }),
                    json!({ "title": "D", "price": 40 }),
                ],
                None,
            )
            .await;

            // Current Run 1 (same job size = 4): `price` disappears on 2 of 4 records (50% = 5000 bps).
            run_records_crawl(
                client,
                "cur-missing",
                vec![
                    json!({ "title": "A" }),
                    json!({ "title": "B", "price": null }),
                    json!({ "title": "C", "price": 30 }),
                    json!({ "title": "D", "price": 40 }),
                ],
                None,
            )
            .await;

            // Current Run 2 (same job size = 4): `price` is wrong-but-present ("TBD") on all 4 records.
            run_records_crawl(
                client,
                "cur-wrong-present",
                vec![
                    json!({ "title": "A", "price": "TBD" }),
                    json!({ "title": "B", "price": "TBD" }),
                    json!({ "title": "C", "price": "TBD" }),
                    json!({ "title": "D", "price": "TBD" }),
                ],
                None,
            )
            .await;

            // Current Run 3: 4 of 5 records have `price` (exactly 8000 bps) for boundary checks.
            run_records_crawl(
                client,
                "cur-boundary",
                vec![
                    json!({ "title": "1", "price": 1 }),
                    json!({ "title": "2", "price": 2 }),
                    json!({ "title": "3", "price": 3 }),
                    json!({ "title": "4", "price": 4 }),
                    json!({ "title": "5" }),
                ],
                None,
            )
            .await;

            let complete_drop = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-missing",
                        "history_run_ids": ["hist-1"],
                        "dataset": "pages",
                        "fields": ["title", "price"],
                        "thresholds": { "max_field_drop_bps": 4000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let sample_drop = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-missing",
                        "history_run_ids": ["hist-1"],
                        "dataset": "pages",
                        "fields": ["title", "price"],
                        "sample_size": 2,
                        "thresholds": { "max_field_drop_bps": 4000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let wrong_present = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-wrong-present",
                        "history_run_ids": ["hist-1"],
                        "dataset": "pages",
                        "fields": ["title", "price"],
                        "thresholds": { "max_field_drop_bps": 1000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let below = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-boundary",
                        "dataset": "pages",
                        "fields": ["price"],
                        "thresholds": { "min_field_coverage_bps": 7999 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let at_bound = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-boundary",
                        "dataset": "pages",
                        "fields": ["price"],
                        "thresholds": { "min_field_coverage_bps": 8000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let above = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-boundary",
                        "dataset": "pages",
                        "fields": ["price"],
                        "thresholds": { "min_field_coverage_bps": 8001 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            (
                complete_drop,
                sample_drop,
                wrong_present,
                below,
                at_bound,
                above,
            )
        },
    )
    .0;

    // Complete population rejects a 5000 bps drop against max 4000 bps.
    let c = &complete_drop["result"];
    assert_eq!(c["status"], json!("rejected"), "{c}");
    assert_eq!(c["population"], json!("complete"), "{c}");
    assert_eq!(c["findings"][0]["severity"], json!("reject"), "{c}");
    assert_eq!(c["findings"][0]["field"], json!("price"), "{c}");
    assert_eq!(c["field_coverage"][1]["numerator"], json!(2), "{c}");
    assert_eq!(c["field_coverage"][1]["denominator"], json!(4), "{c}");
    assert_eq!(c["field_coverage"][1]["coverage_bps"], json!(5000), "{c}");
    assert_eq!(c["field_coverage"][1]["delta_bps"], json!(-5000), "{c}");

    // Sample warns ONLY (never rejects) and flags incomplete coverage.
    let s = &sample_drop["result"];
    assert_eq!(s["status"], json!("warned"), "{s}");
    assert_eq!(s["population"], json!("sample"), "{s}");
    assert_eq!(s["incomplete_coverage"], json!(true), "{s}");
    assert_eq!(s["findings"][0]["severity"], json!("warn"), "{s}");

    // Wrong-but-present value on same job size maintains 100% presence coverage.
    let w = &wrong_present["result"];
    assert_eq!(w["status"], json!("passed"), "{w}");
    assert_eq!(w["field_coverage"][1]["numerator"], json!(4), "{w}");
    assert_eq!(w["field_coverage"][1]["coverage_bps"], json!(10_000), "{w}");

    // Boundary checks: 8000 bps passes 7999 & 8000, rejects 8001.
    assert_eq!(below["result"]["status"], json!("passed"), "{below}");
    assert_eq!(at_bound["result"]["status"], json!("passed"), "{at_bound}");
    assert_eq!(above["result"]["status"], json!("rejected"), "{above}");
}

/// Suppresses conclusions on inaccessible history (without inventing zero or revealing rows),
/// changed eligibility filter, and zero denominator while preserving known counts.
/// Covers: `setting:crawl.yield.eligibility`
#[test]
fn suppresses_on_inaccessible_changed_eligibility_and_zero_denominator() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_| Page::html("<html><body>ok</body></html>"));
    let engine = engine_with(site.tiers());

    let (inaccessible, changed_elig, zero_den) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            run_records_crawl(
                client,
                "hist-elig",
                vec![json!({ "title": "A", "price": 10 })],
                Some(json!({
                    "crawl": { "yield": { "min_documents": 1, "eligibility": "fields:price" } }
                })),
            )
            .await;
            run_records_crawl(
                client,
                "cur-elig",
                vec![json!({ "title": "A", "price": 10 })],
                Some(json!({
                    "crawl": { "yield": { "min_documents": 1, "eligibility": "committed" } }
                })),
            )
            .await;
            run_records_crawl(client, "cur-empty", vec![Value::Null], None).await;

            let inaccessible = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-elig",
                        "history_run_ids": ["unauthorized-or-missing-run"],
                        "dataset": "pages",
                        "fields": ["price"],
                        "thresholds": { "max_field_drop_bps": 1000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let changed_elig = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-elig",
                        "history_run_ids": ["hist-elig"],
                        "dataset": "pages",
                        "fields": ["price"],
                        "thresholds": { "max_field_drop_bps": 1000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let zero_den = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "cur-empty",
                        "dataset": "pages",
                        "fields": ["price"],
                        "thresholds": { "min_field_coverage_bps": 5000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            (inaccessible, changed_elig, zero_den)
        },
    )
    .0;

    let i = &inaccessible["result"];
    assert_eq!(i["status"], json!("suppressed"), "{i}");
    assert_eq!(i["incomplete_coverage"], json!(true), "{i}");
    assert_eq!(i["history"][0]["accessible"], json!(false), "{i}");
    assert!(
        i["history"][0].get("records_total").is_none(),
        "must not invent zero: {i}"
    );
    assert!(
        i["history"][0].get("errors").is_none(),
        "must not leak unauthorized data: {i}"
    );
    assert_eq!(
        i["current"]["records_total"],
        json!(1),
        "known counts preserved: {i}"
    );

    let e = &changed_elig["result"];
    assert_eq!(e["status"], json!("suppressed"), "{e}");
    assert_eq!(e["history"][0]["accessible"], json!(true), "{e}");
    assert_eq!(e["history"][0]["comparable"], json!(false), "{e}");
    assert_eq!(
        e["history"][0]["exclusion_reason"],
        json!("mismatched_eligibility"),
        "{e}"
    );
    assert_eq!(
        e["history"][0]["records_total"],
        json!(1),
        "known counts preserved: {e}"
    );

    let z = &zero_den["result"];
    assert_eq!(z["status"], json!("suppressed"), "{z}");
    assert!(
        z["field_coverage"][0].get("coverage_bps").is_none(),
        "zero denominator must not invent zero coverage: {z}"
    );
    assert!(
        z["suppressed_reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("zero_denominator")),
        "{z}"
    );
}

/// Distinguishes blocked responses, `response_unavailable`, and page failures separately.
#[test]
fn distinguishes_blocked_unavailable_and_page_failure() {
    let counts = RequestCounts {
        succeeded: 1,
        blocked: 1,
        failed: 2,
        skipped: 1,
        by_error_code: vec![
            CountOf {
                name: "response_unavailable".to_owned(),
                count: 1,
            },
            CountOf {
                name: "handler_failed".to_owned(),
                count: 1,
            },
        ],
        ..RequestCounts::default()
    };
    let breakdown = crate::quality_compare::breakdown_errors(&counts);
    assert_eq!(breakdown.succeeded, 1);
    assert_eq!(breakdown.blocked, 1);
    assert_eq!(breakdown.response_unavailable, 1);
    assert_eq!(breakdown.failed, 1);
    assert_eq!(breakdown.skipped, 1);
    assert_eq!(breakdown.denominator, 4);
    assert_eq!(breakdown.blocked_bps, Some(2500));
    assert_eq!(breakdown.unavailable_bps, Some(2500));
    assert_eq!(breakdown.failed_bps, Some(2500));
}

/// Keeps the current Run and an older ending separate across stop/resume, and
/// shows no historical conclusion from stale (non-finished) or self-referential
/// history.
#[test]
fn resume_keeps_current_run_and_older_ending_separate_and_suppresses_stale_history() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_| Page::html("<html><body>ok</body></html>"));
    let engine = engine_with(site.tiers());

    let compared = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. Start a stale Run and stop it before finishing so it is never finished.
            let stale_start = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "stale-stopped",
                        "seeds": [
                            { "url": "https://shop.test/stale/0", "label": "page" },
                            { "url": "https://shop.test/stale/1", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "handler": { "concurrency": 1 },
                                "yield": { "min_documents": 2 },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(stale_start["error"].is_null(), "{stale_start}");
            let stale_stop = client
                .call(
                    "run.stop",
                    json!({ "run_id": "stale-stopped" }),
                    &mut |_| Reply::Records(vec![json!({ "title": "S0", "price": 1 })]),
                )
                .await;
            assert!(stale_stop["error"].is_null(), "{stale_stop}");

            // 2. Start `resume-sep` (min_documents=2), stop after committing 1st record
            //    so an older `stopped` ending is recorded in `yield_endings`.
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "resume-sep",
                        "seeds": [
                            { "url": "https://shop.test/res/0", "label": "page" },
                            { "url": "https://shop.test/res/1", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "handler": { "concurrency": 1 },
                                "yield": { "min_documents": 2 },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");
            let mut delivered_first = false;
            let stopped = client
                .call("run.stop", json!({ "run_id": "resume-sep" }), &mut |req| {
                    let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                    if !delivered_first && url.ends_with("/0") {
                        delivered_first = true;
                        Reply::Records(vec![json!({ "title": "R0", "price": 10 })])
                    } else {
                        Reply::Silent
                    }
                })
                .await;
            assert!(stopped["error"].is_null(), "{stopped}");
            assert_eq!(
                stopped["result"]["lifecycle"],
                json!("stopped"),
                "{stopped}"
            );

            // 3. Resume `resume-sep` and finish cleanly with both documents committed.
            let resumed = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "resume-sep",
                        "seeds": [
                            { "url": "https://shop.test/res/0", "label": "page" },
                            { "url": "https://shop.test/res/1", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "handler": { "concurrency": 1 },
                                "yield": { "min_documents": 2 },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(resumed["error"].is_null(), "{resumed}");
            assert_eq!(
                resumed["result"]["started_as"],
                json!("resumed"),
                "{resumed}"
            );

            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "resume-sep" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                        Reply::Records(vec![json!({ "title": url, "price": 20 })])
                    },
                )
                .await;
            assert!(finished["error"].is_null(), "{finished}");
            assert_eq!(
                finished["result"]["lifecycle"],
                json!("finished"),
                "{finished}"
            );

            client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "resume-sep",
                        "history_run_ids": ["resume-sep", "stale-stopped"],
                        "dataset": "pages",
                        "fields": ["title", "price"],
                        "thresholds": { "max_field_drop_bps": 1000 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    )
    .0;

    let res = &compared["result"];
    assert_eq!(res["status"], json!("suppressed"), "{res}");
    assert_eq!(res["current"]["lifecycle"], json!("finished"), "{res}");
    assert_eq!(res["current"]["records_total"], json!(2), "{res}");
    let prior = res["current"]["prior_endings"]
        .as_array()
        .expect("prior_endings array");
    assert!(
        prior
            .iter()
            .any(|ending| ending["lifecycle"] == json!("stopped")),
        "older stopped ending must be preserved separately from finished Run: {res}"
    );
    assert_eq!(res["history"][0]["comparable"], json!(false), "{res}");
    assert_eq!(
        res["history"][0]["exclusion_reason"],
        json!("same_run_as_current"),
        "{res}"
    );
    assert_eq!(res["history"][1]["comparable"], json!(false), "{res}");
    assert_eq!(
        res["history"][1]["exclusion_reason"],
        json!("history_not_finished"),
        "{res}"
    );
}

/// Live crawl integration test distinguishing blocked responses, unavailable
/// responses (503), and page handler failures separately with boundary thresholds.
#[test]
fn live_crawl_distinguishes_blocked_unavailable_and_page_failure_thresholds() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/unavailable" => Page::new(503, "text/plain", "service unavailable"),
        _ => Page::html("<html><body>ok</body></html>"),
    });
    let engine = engine_with(site.tiers());

    let (at_bound, block_breach, unavail_breach, err_breach) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "live-errors",
                        "seeds": [
                            { "url": "https://shop.test/ok", "label": "page" },
                            { "url": "https://shop.test/blocked", "label": "page" },
                            { "url": "https://shop.test/unavailable", "label": "page" },
                            { "url": "https://shop.test/failed", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": { "retry": { "max": 0 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "live-errors" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                        if url.ends_with("/blocked") {
                            Reply::Blocked("captcha")
                        } else if url.ends_with("/failed") {
                            Reply::Fails("handler_failed", false)
                        } else {
                            Reply::Records(vec![json!({ "title": "ok", "price": 10 })])
                        }
                    },
                )
                .await;
            assert!(finished["error"].is_null(), "{finished}");

            let at_bound = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "live-errors",
                        "dataset": "pages",
                        "thresholds": {
                            "max_blocked_bps": 2500,
                            "max_unavailable_bps": 2500,
                            "max_error_bps": 2500,
                        }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let block_breach = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "live-errors",
                        "dataset": "pages",
                        "thresholds": { "max_blocked_bps": 2499 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let unavail_breach = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "live-errors",
                        "dataset": "pages",
                        "thresholds": { "max_unavailable_bps": 2499 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let err_breach = client
                .call(
                    "run.compare_quality",
                    json!({
                        "run_id": "live-errors",
                        "dataset": "pages",
                        "thresholds": { "max_error_bps": 2499 }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (at_bound, block_breach, unavail_breach, err_breach)
        },
    )
    .0;

    let ok = &at_bound["result"];
    assert_eq!(ok["status"], json!("passed"), "{ok}");
    let errs = &ok["current"]["errors"];
    assert_eq!(errs["succeeded"], json!(1), "{ok}");
    assert_eq!(errs["blocked"], json!(1), "{ok}");
    assert_eq!(errs["response_unavailable"], json!(1), "{ok}");
    assert_eq!(errs["failed"], json!(1), "{ok}");
    assert_eq!(errs["denominator"], json!(4), "{ok}");
    assert_eq!(errs["blocked_bps"], json!(2500), "{ok}");
    assert_eq!(errs["unavailable_bps"], json!(2500), "{ok}");
    assert_eq!(errs["failed_bps"], json!(2500), "{ok}");

    assert_eq!(
        block_breach["result"]["status"],
        json!("rejected"),
        "{block_breach}"
    );
    assert_eq!(
        block_breach["result"]["findings"][0]["code"],
        json!("blocked_rate_exceeded"),
        "{block_breach}"
    );

    assert_eq!(
        unavail_breach["result"]["status"],
        json!("rejected"),
        "{unavail_breach}"
    );
    assert_eq!(
        unavail_breach["result"]["findings"][0]["code"],
        json!("unavailable_rate_exceeded"),
        "{unavail_breach}"
    );

    assert_eq!(
        err_breach["result"]["status"],
        json!("rejected"),
        "{err_breach}"
    );
    assert_eq!(
        err_breach["result"]["findings"][0]["code"],
        json!("error_rate_exceeded"),
        "{err_breach}"
    );
}
