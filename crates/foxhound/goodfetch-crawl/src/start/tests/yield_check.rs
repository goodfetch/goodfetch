//! Minimum useful-document yield, source completeness, and retry parity tests
//! through the public crawl interface over the in-memory network
//! (spec #4752, issue #4846).

use goodfetch_sync::{Arc, AtomicBool, AtomicUsize, Ordering};

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::foxhound::yield_check::{
    REPORT_PART_FAILED, SOURCE_FAILED, YIELD_EVIDENCE_UNAVAILABLE, YIELD_SHORTFALL, YieldStatus,
    build_comparison_input,
};
use goodfetch_protocol::run::{Completeness, Lifecycle, Verdict};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Reply, crawl, crawl_on, default_dependencies, engine_with, seeds};

fn verdict_codes(report: &Value) -> Vec<&str> {
    report["verdict_reasons"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["code"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn completeness_codes(report: &Value) -> Vec<&str> {
    report["completeness_reasons"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["code"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn find_run_sqlite(root: &std::path::Path) -> std::path::PathBuf {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some("run.sqlite") {
                return path;
            }
        }
    }
    panic!("run.sqlite not found under {}", root.display());
}

/// Refuses unavailable required output before sending any request:
/// `crawl.yield.min_documents` with default `records` output while
/// `dataset.records` is `false` fails with `setting_not_applicable`.
/// Covers: `setting:crawl.yield.min_documents`, `setting:crawl.yield.output`
#[test]
fn refuses_unavailable_required_output_before_sending() {
    let env = TestEnv::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let site = MemorySite::new(move |_| {
        hits_ref.fetch_add(1, Ordering::SeqCst);
        Page::html("<html><body>ok</body></html>")
    });
    let engine = engine_with(site.tiers());

    let (reply, _) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "refuse-records-off",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {
                            "dataset": { "records": false },
                            "crawl": { "yield": { "min_documents": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(
        reply["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{reply}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no request may be sent");

    // Also refuse `dataset:default` when explicit Datasets omit `"default"`,
    // unknown `label:` when `labels` is empty, and `min_documents: 0`.
    let (bad_default_ds, bad_empty_label, zero_min) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let bad_default_ds = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "refuse-default-ds",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "crawl": { "yield": { "min_documents": 1, "output": "dataset:default" } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let bad_empty_label = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "refuse-empty-labels",
                        "seeds": seeds(1),
                        "labels": {},
                        "settings": {
                            "crawl": { "yield": { "min_documents": 1, "eligibility": "label:nonexistent" } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let zero_min = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "refuse-zero-min",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "yield": { "min_documents": 0 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (bad_default_ds, bad_empty_label, zero_min)
        },
    )
    .0;
    assert_eq!(
        bad_default_ds["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{bad_default_ds}"
    );
    assert_eq!(
        bad_empty_label["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{bad_empty_label}"
    );
    assert_eq!(
        zero_min["error"]["data"]["code"],
        json!("setting_invalid"),
        "{zero_min}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no request may be sent");
}

/// A blocked seed yields zero without a minimum (not rejected), while a
/// minimum of 1 rejects that proven zero with `yield_shortfall`.
#[test]
fn blocked_seed_zero_passes_without_minimum_and_rejects_with_minimum_one() {
    let env_no_min = TestEnv::new();
    let no_min = crawl(
        || default_dependencies(&env_no_min, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "blocked-no-min",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "blocked-no-min" }),
                    &mut |_| Reply::Blocked("captcha"),
                )
                .await
        },
    );
    assert_ne!(no_min["result"]["verdict"], json!("rejected"), "{no_min}");
    assert!(
        no_min["result"].get("yield_report").is_none(),
        "disabled yield check must emit no yield_report: {no_min}"
    );

    let env_min = TestEnv::new();
    let with_min = crawl(
        || default_dependencies(&env_min, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "blocked-min-1",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "yield": { "min_documents": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "blocked-min-1" }),
                    &mut |_| Reply::Blocked("captcha"),
                )
                .await
        },
    );
    let report = &with_min["result"];
    assert_eq!(report["verdict"], json!("rejected"), "{report}");
    assert!(verdict_codes(report).contains(&YIELD_SHORTFALL), "{report}");
    assert_eq!(report["yield_report"]["qualified"], json!(0), "{report}");
    assert_eq!(
        report["yield_report"]["status"],
        json!("shortfall"),
        "{report}"
    );
}

/// A redirect, five pushed Records, a retry, and a second request hitting the
/// same normalized final URL earn 1 credit total; a distinct mirror earns a
/// second credit (2 total); a failed attempt earns 0.
/// Covers: `setting:crawl.yield.min_documents`, `setting:crawl.yield.output`, `setting:crawl.yield.normalize_url`
#[test]
fn redirect_five_records_retry_and_duplicate_final_url_earn_one_distinct_mirror_earns_two() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.as_str() {
        "https://shop.test/old" => Page::new(302, "text/plain", "")
            .with_header("location", "https://shop.test/article?account=1"),
        "https://shop.test/article?account=1"
        | "https://shop.test/article?account=2"
        | "https://mirror.test/article"
        | "https://shop.test/fails" => Page::html("<html><body>ok</body></html>"),
        _ => Page::not_found(),
    });
    let engine = engine_with(site.tiers());

    let (report, _) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "dedup-credits",
                        "seeds": [
                            { "url": "https://shop.test/old", "label": "page" },
                            { "url": "https://shop.test/article?account=2", "label": "page" },
                            { "url": "https://mirror.test/article", "label": "page" },
                            { "url": "https://shop.test/fails", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "yield": {
                                    "min_documents": 2,
                                    "output": "records",
                                    "normalize_url": "strip_query",
                                }
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");
            let mut old_attempts = 0_u32;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "dedup-credits" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                        if url == "https://shop.test/old" {
                            old_attempts += 1;
                            if old_attempts == 1 {
                                return Reply::Fails("handler_failed", true);
                            }
                            // Push 5 Records on the redirected retry: still 1 credit.
                            return Reply::Records(vec![
                                json!({"n": 1}),
                                json!({"n": 2}),
                                json!({"n": 3}),
                                json!({"n": 4}),
                                json!({"n": 5}),
                            ]);
                        }
                        if url == "https://shop.test/fails" {
                            return Reply::Fails("handler_failed", false);
                        }
                        Reply::Records(vec![json!({"url": url})])
                    },
                )
                .await
        },
    );

    let result = &report["result"];
    assert_eq!(result["verdict"], json!("verified"), "{result}");
    assert_eq!(result["yield_report"]["qualified"], json!(2), "{result}");
    assert_eq!(
        result["yield_report"]["status"],
        json!("passed"),
        "{result}"
    );
}

/// Stop below minimum -> stopped, rejected, incomplete, `baseline_eligible=false`;
/// resume in a fresh engine instance and earn remaining credits -> finished,
/// verified, complete, preserving the earlier stopped ending in `prior_endings`.
#[test]
fn stop_below_minimum_then_resume_in_fresh_engine_preserves_prior_ending() {
    let env = TestEnv::new();
    let run_id = "stop-resume-yield";
    let all_seeds: Vec<Value> = (1..=5)
        .map(|i| json!({ "url": format!("https://shop.test/page/{i}"), "label": "page" }))
        .collect();
    let start_params = json!({
        "run_id": run_id,
        "seeds": all_seeds,
        "labels": { "page": {} },
        "datasets": [{ "name": "pages" }],
        "settings": {
            "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
            "crawl": {
                "yield": { "min_documents": 5 },
            },
        },
    });

    // First process: stop early before all 5 pages finish -> stopped + rejected + incomplete.
    let stopped = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call("crawl.start", start_params.clone(), &mut |_| Reply::Silent)
                .await;
            assert!(started["error"].is_null(), "{started}");
            client
                .call("run.abort", json!({ "run_id": run_id }), &mut |_| {
                    Reply::Silent
                })
                .await
        },
    );
    assert!(stopped["error"].is_null(), "{stopped}");
    let stopped_report = &stopped["result"];
    assert_eq!(
        stopped_report["lifecycle"],
        json!("stopped"),
        "{stopped_report}"
    );
    assert_eq!(
        stopped_report["verdict"],
        json!("rejected"),
        "{stopped_report}"
    );
    assert_eq!(
        stopped_report["completeness"],
        json!("incomplete"),
        "{stopped_report}"
    );
    assert!(
        verdict_codes(stopped_report).contains(&YIELD_SHORTFALL),
        "{stopped_report}"
    );
    assert_eq!(
        stopped_report["yield_report"]["comparison"]["baseline_eligible"],
        json!(false),
        "{stopped_report}"
    );

    // Fresh engine instance (same TestEnv): resume and finish all 5 pages.
    let finished = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call("crawl.start", start_params, &mut |_| Reply::Silent)
                .await;
            client
                .call("run.finish", json!({ "run_id": run_id }), &mut |req| {
                    Reply::Records(vec![json!({"url": req["url"]})])
                })
                .await
        },
    );
    let final_report = &finished["result"];
    assert_eq!(
        final_report["lifecycle"],
        json!("finished"),
        "{final_report}"
    );
    assert_eq!(final_report["verdict"], json!("verified"), "{final_report}");
    assert_eq!(
        final_report["completeness"],
        json!("complete"),
        "{final_report}"
    );
    assert_eq!(
        final_report["yield_report"]["qualified"],
        json!(5),
        "{final_report}"
    );
    assert_eq!(
        final_report["yield_report"]["status"],
        json!("passed"),
        "{final_report}"
    );
    let prior = final_report["yield_report"]["prior_endings"]
        .as_array()
        .expect("prior_endings must preserve the earlier stopped ending");
    assert_eq!(prior.len(), 1, "{final_report}");
    assert_eq!(prior[0]["lifecycle"], json!("stopped"), "{final_report}");
    assert_eq!(prior[0]["verdict"], json!("rejected"), "{final_report}");
}

/// Admitted sitemap failure, nested sitemap parse failure, and syndication feed
/// failure each mark batch coverage `incomplete` with `source_failed` (counted
/// once per affected source) even when all pages arrived and the minimum passed,
/// creating no synthetic failed page, no retry, and no rejection. Contrasts a
/// valid empty sitemap (`complete`).
#[test]
fn failed_admitted_sources_mark_batch_incomplete_without_synthetic_pages_or_retries() {
    let env = TestEnv::new();
    let bad_sitemap_hits = Arc::new(AtomicUsize::new(0));
    let bad_sitemap_hits_ref = Arc::clone(&bad_sitemap_hits);
    let good_sitemap = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
        "<url><loc>https://shop.test/p/1</loc></url>",
        "<url><loc>https://shop.test/p/2</loc></url>",
        "</urlset>",
    );
    let index_sitemap = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
        "<sitemap><loc>https://shop.test/nested-bad.xml</loc></sitemap>",
        "</sitemapindex>",
    );
    let empty_sitemap = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"></urlset>"#,
    );

    let site = MemorySite::new(move |url| match url.as_str() {
        "https://shop.test/good.xml" => Page::new(200, "application/xml", good_sitemap),
        "https://shop.test/index.xml" => Page::new(200, "application/xml", index_sitemap),
        "https://shop.test/nested-bad.xml" => {
            bad_sitemap_hits_ref.fetch_add(1, Ordering::SeqCst);
            Page::new(200, "application/xml", "<not-valid-xml")
        }
        "https://shop.test/bad-feed.xml" => Page::new(500, "text/plain", "error"),
        "https://shop.test/empty.xml" => Page::new(200, "application/xml", empty_sitemap),
        "https://shop.test/p/1" | "https://shop.test/p/2" => {
            Page::html("<html><body>ok</body></html>")
        }
        _ => Page::not_found(),
    });
    let engine = engine_with(site.tiers());

    // Case 1: 2 of 2 pages delivered + nested parse failure + failed feed ->
    // verdict verified (min 2 passed), completeness incomplete with source_failed=2,
    // 0 failed pages, retry_failed returns 0 and makes 0 new origin requests.
    let ((report, failed_list, retried), _) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "source-failures",
                        "seeds": [
                            { "sitemap": "https://shop.test/good.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "sitemap": "https://shop.test/index.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "syndication": "https://shop.test/bad-feed.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": { "retry": { "max": 0 }, "yield": { "min_documents": 2 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "source-failures" }),
                    &mut |req| Reply::Records(vec![json!({"url": req["request"]["url"]})]),
                )
                .await;
            let failed_list = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": "source-failures" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let hits_before_retry = bad_sitemap_hits.load(Ordering::SeqCst);
            let retried = client
                .call(
                    "run.retry_failed",
                    json!({ "run_id": "source-failures" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(
                bad_sitemap_hits.load(Ordering::SeqCst),
                hits_before_retry,
                "source-only failure must yield no new origin visit on retry_failed"
            );
            (report, failed_list, retried)
        },
    );

    let r = &report["result"];
    assert_eq!(r["verdict"], json!("verified"), "{r}");
    assert_eq!(r["completeness"], json!("incomplete"), "{r}");
    assert!(completeness_codes(r).contains(&SOURCE_FAILED), "{r}");
    let source_reason = r["completeness_reasons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|reason| reason["code"] == json!(SOURCE_FAILED))
        .expect("source_failed reason present");
    assert_eq!(source_reason["count"], json!(2), "{r}");
    assert_eq!(
        r["requests"]["failed"],
        json!(0),
        "no synthetic failed page: {r}"
    );
    assert_eq!(
        failed_list["result"]["requests"].as_array().map(Vec::len),
        Some(0),
        "{failed_list}"
    );
    assert_eq!(retried["result"]["readmitted"], json!(0), "{retried}");

    // Case 2: contrast valid empty sitemap, duplicate sitemap, policy-excluded
    // nested sitemap (`out_of_scope`), and capped nested sitemap (`max_sitemap_nesting`):
    // none of them triggers `source_failed` (#4846).
    let nested_scope_and_cap_sitemap = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
        "<sitemap><loc>https://other-host.test/outside.xml</loc></sitemap>",
        "<sitemap><loc>https://shop.test/deep-1.xml</loc></sitemap>",
        "</sitemapindex>",
    );
    let deep_1_sitemap = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
        "<sitemap><loc>https://shop.test/deep-2.xml</loc></sitemap>",
        "</sitemapindex>",
    );
    let contrast_site = MemorySite::new(move |url| match url.as_str() {
        "https://shop.test/index-contrast.xml" => {
            Page::new(200, "application/xml", nested_scope_and_cap_sitemap)
        }
        "https://shop.test/deep-1.xml" => Page::new(200, "application/xml", deep_1_sitemap),
        "https://shop.test/empty.xml" | "https://shop.test/deep-2.xml" => {
            Page::new(200, "application/xml", empty_sitemap)
        }
        _ => Page::not_found(),
    });
    let contrast_engine = engine_with(contrast_site.tiers());
    let (empty_report, contrast_report) = crawl_on(
        &contrast_engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "empty-dup-sitemap-ok",
                        "seeds": [
                            { "sitemap": "https://shop.test/empty.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "sitemap": "https://shop.test/empty.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                        ],
                        "labels": { "page": {} },
                        "settings": { "politeness": { "domain": { "delay": 0 } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let empty_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "empty-dup-sitemap-ok" }),
                    &mut |_| Reply::Silent,
                )
                .await;

            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "excluded-and-capped-sitemaps",
                        "seeds": [
                            { "sitemap": "https://shop.test/index-contrast.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                        ],
                        "labels": { "page": {} },
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": { "max_sitemap_nesting": 1 },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let contrast_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "excluded-and-capped-sitemaps" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (empty_report, contrast_report)
        },
    )
    .0;
    assert_eq!(
        empty_report["result"]["completeness"],
        json!("complete"),
        "{empty_report}"
    );
    assert!(
        !completeness_codes(&empty_report["result"]).contains(&SOURCE_FAILED),
        "{empty_report}"
    );
    assert!(
        !completeness_codes(&contrast_report["result"]).contains(&SOURCE_FAILED),
        "excluded/capped sources must stay under their own rules, not `source_failed`: {contrast_report}"
    );
    assert!(
        completeness_codes(&contrast_report["result"]).contains(&"crawl.max_sitemap_nesting"),
        "capped nested sitemap must still record `crawl.max_sitemap_nesting`: {contrast_report}"
    );
}

/// `run.retry_failed` checks for an interrupted Run (`lifecycle = 'running'`
/// with no live writer) BEFORE returning a zero readmitted count.
#[test]
fn retry_failed_reports_interrupted_before_returning_zero() {
    let env = TestEnv::new();
    let home = env.home().to_owned();

    // Run a clean crawl with 0 failed requests, then flip its persisted
    // lifecycle to `running` to simulate an interrupted Run with no owner.
    crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "interrupted-zero",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "interrupted-zero" }),
                    &mut |req| Reply::Records(vec![json!({"url": req["url"]})]),
                )
                .await
        },
    );

    let db = find_run_sqlite(&home);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("UPDATE run SET lifecycle = 'running'", [])
        .unwrap();
    drop(conn);

    // Fresh engine with no live owner: retry_failed must return `run_interrupted`,
    // NOT `{ readmitted: 0 }`.
    let reply = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "run.retry_failed",
                    json!({ "run_id": "interrupted-zero" }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("run_interrupted"),
        "{reply}"
    );
}

/// Unavailable evidence (`fill_without_state`) marks `needs_review` with
/// `yield_evidence_unavailable` unless already `rejected`, and controlled
/// missing-keys comparison preserves the unchanged missing set while
/// withholding deletion for shortfall, unavailable evidence, or incomplete/unverified coverage.
#[test]
fn unavailable_evidence_and_controlled_comparison_decisions() {
    // 1. Real durable-write failure (`Ended::Unwritten` via epoch fence) with
    // `crawl.yield.min_documents` -> unavailable + needs_review, never verified.
    let env = TestEnv::new();
    let home = env.home().to_owned();
    let reply = crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "unwritten-yield",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {
                            "timeout": { "handler": 1000 },
                            "run_state": { "durability": "full" },
                            "crawl": { "yield": { "min_documents": 10 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let db = find_run_sqlite(&home);
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute("UPDATE run SET epoch = epoch + 1", [])
                .unwrap();
            drop(conn);
            client
                .call(
                    "run.stop",
                    json!({ "run_id": "unwritten-yield" }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );
    let report = &reply["result"];
    assert_eq!(report["verdict"], json!("needs_review"), "{report}");
    assert!(
        verdict_codes(report).contains(&YIELD_EVIDENCE_UNAVAILABLE),
        "{report}"
    );
    assert_eq!(
        report["yield_report"]["status"],
        json!("unavailable"),
        "{report}"
    );
    assert!(
        report["yield_report"].get("qualified").is_none(),
        "{report}"
    );

    // 2. Missing `useful_documents` table and failed report sub-component in
    // `CrawlParts::fill` must both mark `needs_review` (never invent proven zero
    // or leave `Verified`; #4846).
    let env_missing = TestEnv::new();
    let home_missing = env_missing.home().to_owned();
    let aborted = crawl(
        || default_dependencies(&env_missing, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "missing-useful-table",
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "yield": { "min_documents": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "run.abort",
                    json!({ "run_id": "missing-useful-table" }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );
    assert!(aborted["error"].is_null(), "{aborted}");
    let db = find_run_sqlite(&home_missing);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let stored_raw: String = conn
        .query_row("SELECT report FROM run", [], |row| row.get(0))
        .unwrap();
    let mut report: goodfetch_protocol::run::RunReport = serde_json::from_str(&stored_raw).unwrap();
    report.verdict = Verdict::Verified;
    report.verdict_reasons.clear();
    report.kind_parts.clear();
    conn.execute("DROP TABLE useful_documents", []).unwrap();
    conn.execute("DROP TABLE learned_rules", []).unwrap();
    goodfetch_engine::runs::ReportPart::fill(&crate::report::CrawlParts, &conn, &mut report)
        .unwrap();
    goodfetch_engine::runs::ReportPart::finalize(&crate::report::CrawlParts, &conn, &mut report);
    drop(conn);
    let mr = serde_json::to_value(&report).unwrap();
    assert_eq!(mr["verdict"], json!("needs_review"), "{mr}");
    assert!(
        verdict_codes(&mr).contains(&YIELD_EVIDENCE_UNAVAILABLE),
        "dropped useful_documents must be unavailable, not proven zero: {mr}"
    );
    assert!(
        verdict_codes(&mr).contains(&REPORT_PART_FAILED),
        "failed CrawlParts sub-component must mark report_part_failed: {mr}"
    );
    assert_eq!(mr["yield_report"]["status"], json!("unavailable"), "{mr}");
    assert!(mr["yield_report"].get("qualified").is_none(), "{mr}");

    // 3. Controlled comparison input across no-min, pass, unrelated review,
    // shortfall, unavailable, and Complete/Unverified/Incomplete coverage.
    let no_min_complete = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::Verified,
        Completeness::Complete,
        None,
        None,
        YieldStatus::NotDeclared,
    );
    assert!(no_min_complete.eligible_for_deletion_comparison);
    assert!(no_min_complete.baseline_eligible);

    let pass_complete = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::Verified,
        Completeness::Complete,
        Some(90),
        Some(90),
        YieldStatus::Passed,
    );
    assert!(pass_complete.eligible_for_deletion_comparison);
    assert!(pass_complete.baseline_eligible);

    // Unrelated NeedsReview does NOT veto deletion comparison or Baseline (#4752).
    let unrelated_review = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::NeedsReview,
        Completeness::Complete,
        Some(90),
        Some(90),
        YieldStatus::Passed,
    );
    assert!(unrelated_review.eligible_for_deletion_comparison);
    assert!(unrelated_review.baseline_eligible);

    let pass_incomplete = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::Verified,
        Completeness::Incomplete,
        Some(90),
        Some(90),
        YieldStatus::Passed,
    );
    assert!(!pass_incomplete.eligible_for_deletion_comparison);
    assert!(!pass_incomplete.baseline_eligible);

    let pass_unverified = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::Verified,
        Completeness::Unverified,
        Some(90),
        Some(90),
        YieldStatus::Passed,
    );
    assert!(!pass_unverified.eligible_for_deletion_comparison);
    assert!(pass_unverified.baseline_eligible);

    let shortfall = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::Rejected,
        Completeness::Complete,
        Some(90),
        Some(80),
        YieldStatus::Shortfall,
    );
    assert!(!shortfall.eligible_for_deletion_comparison);
    assert!(!shortfall.baseline_eligible);
    assert!(
        shortfall
            .withheld_reasons
            .contains(&YIELD_SHORTFALL.to_owned())
    );

    let unavailable = build_comparison_input(
        Lifecycle::Finished,
        &Verdict::NeedsReview,
        Completeness::Complete,
        Some(90),
        None,
        YieldStatus::Unavailable,
    );
    assert!(!unavailable.eligible_for_deletion_comparison);
    assert!(unavailable.baseline_eligible);
    assert!(
        unavailable
            .withheld_reasons
            .contains(&YIELD_EVIDENCE_UNAVAILABLE.to_owned())
    );
}

async fn wait_progress(
    client: &mut super::Client,
    run_id: &str,
    handler: &mut impl FnMut(&Value) -> Reply,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let mut after: Option<Value> = None;
    for _ in 0..100 {
        let params = match &after {
            None => json!({ "run_id": run_id }),
            Some(pos) => json!({ "run_id": run_id, "after": pos }),
        };
        let resp = client.call("run.progress", params, handler).await;
        assert!(
            resp["error"].is_null(),
            "run.progress failed while waiting for progress: {resp}"
        );
        let result = resp["result"].clone();
        if predicate(&result) {
            return result;
        }
        after = Some(result["position"].clone());
    }
    panic!("wait_progress exceeded 100 polls without matching predicate");
}

/// In a Continuous crawl with `crawl.yield.min_documents` enabled (#4847):
/// - First visit commits a qualifying Record -> minimal SHA-256 identity stored (zero raw URL or content retention).
/// - A subsequent failed revisit preserves previously demonstrated coverage (`qualified == 1`) while Freshness / request counts reflect the failure distinctly.
/// - After `forget_after`, re-seeding readmits the URL (`added == 1`, not duplicate) without earning duplicate credit (`qualified` stays `1`).
/// - Separate `revisit.gone_after` still ends a dead URL as `gone` without erasing prior coverage.
#[test]
fn continuous_crawl_keeps_coverage_across_failed_revisit_forget_after_and_gone() {
    use std::time::Duration;

    let env = TestEnv::new();
    let fail_item1 = Arc::new(AtomicBool::new(false));
    let fail_item1_site = Arc::clone(&fail_item1);
    let gone_hits = Arc::new(AtomicUsize::new(0));
    let gone_hits_site = Arc::clone(&gone_hits);

    let site = MemorySite::new(move |url| {
        if url.path() == "/item-1" {
            if fail_item1_site.load(Ordering::SeqCst) {
                // Revisit fails with 404 (streak 1/2 -> failed immediately) -> must NOT erase demonstrated coverage.
                return Page::not_found();
            }
            return Page::html("<html><body>secret-body-content</body></html>");
        }
        if url.path() == "/vanishing" {
            let n = gone_hits_site.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return Page::html("<html><body>alive-once</body></html>");
            }
            // Subsequent revisits return 410 Gone -> triggers revisit.gone_after.
            return Page::new(410, "text/html", "<html><body>Gone</body></html>");
        }
        Page::not_found()
    });
    let engine = engine_with(site.tiers());
    let home = env.home().to_owned();

    let (add_after_forget, report, outcomes) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut handler = |params: &Value| {
                let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
                Reply::Records(vec![json!({
                    "url": url,
                    "personal_email": "alice@example.test",
                })])
            };

            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "cont-yield-revisit",
                        "seeds": [
                            { "url": "https://site.test/item-1", "label": "page" },
                            { "url": "https://site.test/vanishing", "label": "vanish" },
                        ],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 10_000 },
                                        "change_check": "none",
                                        "gone_after": 2,
                                        "on_error": 60_000
                                    }
                                }
                            },
                            "vanish": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 10_000 },
                                        "change_check": "none",
                                        "gone_after": 1
                                    }
                                }
                            }
                        },
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "continuous": {
                                    "enabled": true,
                                    "forget_after": 15_000
                                },
                                "yield": {
                                    "min_documents": 2
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");

            // Wait for initial visits of both /item-1 and /vanishing to settle.
            let _ = wait_progress(client, "cont-yield-revisit", &mut handler, |p| {
                p["idle"] == json!(true) && p["requests"]["succeeded"] == json!(2)
            })
            .await;

            // Advance 12s -> revisit triggers: /item-1 fails (404, streak 1/2), /vanishing returns 410 (gone).
            fail_item1.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(12)).await;
            let _ = wait_progress(client, "cont-yield-revisit", &mut handler, |p| {
                p["idle"] == json!(true)
                    && p["requests"]["gone"] == json!(1)
                    && p["requests"]["failed"] == json!(1)
            })
            .await;

            // Previously demonstrated coverage (2) must remain intact right after the failed revisit.
            let mid_report = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "cont-yield-revisit" }),
                    &mut handler,
                )
                .await;
            assert_eq!(
                mid_report["result"]["yield_report"]["qualified"],
                json!(2),
                "failed revisit must keep previously demonstrated coverage: {mid_report}"
            );
            assert_eq!(
                mid_report["result"]["yield_report"]["status"],
                json!("running"),
                "live continuous crawl stays running: {mid_report}"
            );

            // Advance 20s past forget_after=15s -> re-seeding /item-1 must readmit it as new,
            // NOT duplicate, and succeeding again must NOT grant duplicate yield credit.
            fail_item1.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(20)).await;
            let add_after_forget = client
                .call(
                    "run.add_seed",
                    json!({
                        "run_id": "cont-yield-revisit",
                        "seed": { "url": "https://site.test/item-1", "label": "page" }
                    }),
                    &mut handler,
                )
                .await;
            let _ = wait_progress(client, "cont-yield-revisit", &mut handler, |p| {
                p["idle"] == json!(true) && p["requests"]["succeeded"] == json!(1)
            })
            .await;

            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "cont-yield-revisit" }),
                    &mut handler,
                )
                .await;
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "cont-yield-revisit" }),
                    &mut handler,
                )
                .await;
            (add_after_forget, report, outcomes)
        },
    )
    .0;

    // Readmission after forget_after succeeded as new (not duplicate).
    assert_eq!(
        add_after_forget["result"]["kind"],
        json!("added"),
        "after forget_after, re-seeding must readmit /item-1: {add_after_forget}"
    );

    let report = &report["result"];
    assert_eq!(report["verdict"], json!("verified"), "{report}");
    assert_eq!(
        report["yield_report"]["status"],
        json!("passed"),
        "previously demonstrated coverage must persist across failed revisit & gone: {report}"
    );
    // Only 2 distinct documents (/item-1 and /vanishing) — re-admitting /item-1 did NOT earn a 3rd credit!
    assert_eq!(
        report["yield_report"]["qualified"],
        json!(2),
        "revisited/readmitted URL must not earn duplicate credit: {report}"
    );
    // Freshness is reported distinctly for the Continuous crawl.
    assert!(
        report.get("freshness").is_some(),
        "Continuous crawl report must keep Freshness distinct: {report}"
    );

    // Separate gone-URL rule in #1862 still marked /vanishing as `gone`.
    let has_gone = outcomes["result"]["outcomes"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["kind"] == json!("gone")));
    assert!(
        has_gone,
        "revisit.gone_after must still end /vanishing as gone: {outcomes}"
    );

    // Inspect SQLite directly: useful_documents stores ONLY 32-char hex digests — zero raw URLs or content!
    let db_path = find_run_sqlite(&home);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let stored: Vec<String> = conn
        .prepare("SELECT identity FROM useful_documents")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(stored.len(), 2);
    for id in &stored {
        assert_eq!(
            id.len(),
            32,
            "identity must be a compact 32-char hex digest"
        );
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!id.contains("item-1") && !id.contains("alice") && !id.contains("secret"));
    }
}

/// Reopening a crawl via `run.retry_failed({ run_id })` without re-passing
/// `crawl.yield.*` in `settings` must recover the persisted `YieldPolicy` from
/// `run.fixed_settings` so retried commits credit `useful_documents` (#4752, #4846).
#[test]
fn retry_failed_without_settings_recovers_persisted_yield_policy() {
    let env = TestEnv::new();
    let fail_seed3 = Arc::new(AtomicBool::new(true));
    let fail_seed3_site = Arc::clone(&fail_seed3);
    let site = MemorySite::new(move |url| {
        if url.path() == "/3" && fail_seed3_site.load(Ordering::SeqCst) {
            return Page::new(500, "text/plain", "temporary failure");
        }
        Page::html("<html><body>ok</body></html>")
    });
    let engine = engine_with(site.tiers());

    let (first_report, retried, second_report) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "retry-yield-recover",
                        "seeds": [
                            { "url": "https://site.test/1", "label": "page" },
                            { "url": "https://site.test/2", "label": "page" },
                            { "url": "https://site.test/3", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "retry": { "max": 0 },
                                "yield": { "min_documents": 3 },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");

            let first_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "retry-yield-recover" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                        Reply::Records(vec![json!({ "url": url })])
                    },
                )
                .await;

            fail_seed3.store(false, Ordering::SeqCst);
            // The report also reads the stored policy directly. Ask the live
            // Run what the retried attempt actually opened with.
            let mut answer_retry = |req: &Value| {
                let url = &req["crawl_request"]["url"];
                Reply::Calls(
                    vec![(
                        "config.explain",
                        json!({
                            "run_id": req["run_id"],
                            "keys": ["crawl.yield.min_documents"]
                        }),
                    )],
                    Box::new(Reply::Records(vec![json!({ "url": url })])),
                )
            };
            let retried = client
                .call(
                    "run.retry_failed",
                    json!({ "run_id": "retry-yield-recover" }),
                    &mut answer_retry,
                )
                .await;
            let second_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "retry-yield-recover" }),
                    &mut answer_retry,
                )
                .await;
            assert_eq!(client.replies[0]["result"]["settings"][0]["value"], 3);
            (first_report, retried, second_report)
        },
    )
    .0;

    let first = &first_report["result"];
    assert_eq!(first["verdict"], json!("rejected"), "{first}");
    assert_eq!(
        first["yield_report"]["status"],
        json!("shortfall"),
        "{first}"
    );
    assert_eq!(first["yield_report"]["qualified"], json!(2), "{first}");

    assert_eq!(retried["result"]["readmitted"], json!(1), "{retried}");

    let second = &second_report["result"];
    assert_eq!(second["verdict"], json!("verified"), "{second}");
    assert_eq!(
        second["yield_report"]["status"],
        json!("passed"),
        "{second}"
    );
    assert_eq!(second["yield_report"]["qualified"], json!(3), "{second}");
}

/// Reopening a stopped crawl via `run.resume({ run_id })` without re-passing
/// `crawl.yield.*` in `settings` must recover the full persisted `YieldPolicy`
/// (including non-default `output`, `eligibility`, and `normalize_url`) (#4752, #4846).
#[test]
fn resume_without_settings_recovers_persisted_yield_policy() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_| Page::html("<html><body>ok</body></html>"));
    let engine = engine_with(site.tiers());

    let (aborted, resumed, finished) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "resume-yield-recover",
                        "seeds": [
                            { "url": "https://site.test/item-1?page=1", "label": "product" },
                            { "url": "https://site.test/item-1?page=2", "label": "product" },
                            { "url": "https://site.test/item-2", "label": "product" },
                            { "url": "https://site.test/ignore", "label": "other" },
                        ],
                        "labels": { "product": {}, "other": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "crawl": {
                                "handler": { "concurrency": 1 },
                                "yield": {
                                    "min_documents": 2,
                                    "output": "dataset:pages",
                                    "eligibility": "label:product",
                                    "normalize_url": "strip_query",
                                },
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");

            // Abort before any document finishes so the first ending is below min_documents.
            let aborted = client
                .call(
                    "run.abort",
                    json!({ "run_id": "resume-yield-recover" }),
                    &mut |_| Reply::Silent,
                )
                .await;

            // Resume WITHOUT re-passing `settings`.
            let resumed = client
                .call(
                    "run.resume",
                    json!({ "run_id": "resume-yield-recover" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "resume-yield-recover" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                        Reply::Records(vec![json!({ "url": url })])
                    },
                )
                .await;
            (aborted, resumed, finished)
        },
    )
    .0;

    assert_eq!(
        aborted["result"]["lifecycle"],
        json!("stopped"),
        "{aborted}"
    );
    assert_eq!(
        aborted["result"]["yield_report"]["status"],
        json!("shortfall"),
        "{aborted}"
    );
    assert!(resumed["error"].is_null(), "{resumed}");

    let report = &finished["result"];
    assert_eq!(report["verdict"], json!("verified"), "{report}");
    assert_eq!(
        report["yield_report"]["status"],
        json!("passed"),
        "{report}"
    );
    // Exactly 2 distinct `product` URLs (`/item-1?page=1` & `/item-1?page=2` collapse under `strip_query`, `other` label excluded).
    assert_eq!(report["yield_report"]["qualified"], json!(2), "{report}");
    assert_eq!(
        report["yield_report"]["output"],
        json!("dataset:pages"),
        "{report}"
    );
    assert_eq!(
        report["yield_report"]["eligibility"],
        json!("label:product"),
        "{report}"
    );
    assert_eq!(
        report["yield_report"]["normalize_url"],
        json!("strip_query"),
        "{report}"
    );
    assert_eq!(
        report["yield_report"]["prior_endings"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "{report}"
    );
}

/// Both `YieldPolicy::from_fixed_settings` and `yield_check::apply_without_state`
/// must ignore `min_documents: 0` (matching `from_resolved`'s `NonZeroU64` guard).
#[test]
fn yield_policy_parsers_ignore_zero_min_documents() {
    use goodfetch_protocol::foxhound::yield_check::CRAWL_YIELD_MIN_DOCUMENTS;
    use goodfetch_protocol::run::RunReport;

    let mut fixed = serde_json::Map::new();
    fixed.insert(CRAWL_YIELD_MIN_DOCUMENTS.name.to_owned(), json!(0));
    assert!(
        crate::yield_check::YieldPolicy::from_fixed_settings(&fixed).is_none(),
        "from_fixed_settings must ignore min_documents: 0"
    );

    let mut report: RunReport = serde_json::from_value(json!({
        "run_id": "zero-min-without-state",
        "lifecycle": "finished",
        "verdict": "verified",
        "completeness": "complete",
        "started_at": "2026-01-01T00:00:00Z",
        "ended_at": "2026-01-01T00:00:01Z",
        "usage": {
            "requests": 0,
            "browser_time": 0,
            "proxy_bytes": 0,
            "model": {
                "calls": 0,
                "tokens": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "reasoning_tokens": 0,
                "price": null
            }
        },
        "settings": [{
            "key": CRAWL_YIELD_MIN_DOCUMENTS.name,
            "products": ["foxhound"],
            "applied": true,
            "value": 0,
            "layer": "run",
            "weakens": false
        }]
    }))
    .unwrap();
    crate::yield_check::apply_without_state(&mut report);
    assert_eq!(report.verdict, Verdict::Verified);
    assert!(report.kind_parts.get("yield_report").is_none());
}

/// Standalone crawl passing `min_documents: 1` while carrying an uncertain
/// Effect must evaluate yield in `ReportPart::finalize` after `UNCERTAIN_EFFECTS`
/// so `pre_yield_verdict`, `comparison.verdict`, and persisted `yield_endings`
/// all record `needs_review` (#4752, #4846, #4847).
#[test]
fn standalone_yield_finalize_observes_post_part_uncertain_effects() {
    let env = TestEnv::new();
    let home = env.home().to_owned();
    let site = MemorySite::new(|_| Page::html("<html><body>ok</body></html>"));
    let engine = engine_with(site.tiers());

    let reply = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "yield-uncertain-effect",
                        "seeds": [{ "url": "https://site.test/only", "label": "page" }],
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                            "run_state": { "durability": "full" },
                            "crawl": { "yield": { "min_documents": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");

            // Record an uncertain Effect in `effect_journal` before `run.finish`.
            let db = find_run_sqlite(&home);
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            conn.execute(
                "INSERT INTO effect_journal (namespace, request_url, request_label, key, repeatable, state, reason, since) \
                 VALUES ('', NULL, NULL, 'order-1', 0, 'uncertain', 'failed_after_send', '2026-01-05T09:00:00Z')",
                [],
            )
            .unwrap();
            drop(conn);

            client
                .call(
                    "run.finish",
                    json!({ "run_id": "yield-uncertain-effect" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap_or("");
                        Reply::Records(vec![json!({ "url": url })])
                    },
                )
                .await
        },
    )
    .0;

    let report = &reply["result"];
    assert_eq!(report["verdict"], json!("needs_review"), "{report}");
    assert!(
        verdict_codes(report).contains(&"uncertain_effects"),
        "{report}"
    );
    assert_eq!(
        report["yield_report"]["status"],
        json!("passed"),
        "{report}"
    );
    assert_eq!(report["yield_report"]["qualified"], json!(1), "{report}");
    assert_eq!(
        report["yield_report"]["pre_yield_verdict"],
        json!("needs_review"),
        "pre_yield_verdict must reflect UNCERTAIN_EFFECTS: {report}"
    );
    assert_eq!(
        report["yield_report"]["comparison"]["verdict"],
        json!("needs_review"),
        "comparison.verdict must reflect UNCERTAIN_EFFECTS: {report}"
    );

    let db = find_run_sqlite(&home);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let ending_raw: String = conn
        .query_row(
            "SELECT yield_json FROM yield_endings ORDER BY position DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let ending: Value = serde_json::from_str(&ending_raw).unwrap();
    assert_eq!(
        ending["verdict"],
        json!("needs_review"),
        "persisted yield_endings row must record needs_review: {ending}"
    );
}
