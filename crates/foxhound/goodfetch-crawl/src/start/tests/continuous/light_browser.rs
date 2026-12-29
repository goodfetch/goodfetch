//! Continuous crawl Revisit parity on browser-backed `light_browser` over
//! scripted in-memory [`BrowserPages`] on the paused clock (Spec #5154,
//! ticket #5169; ADR 0139 and ADR 0140): `last_tier = "light_browser"`,
//! `Page signature` unchanged skip and `on_unchanged: handler`,
//! `revisit_browser_signature`, validator stripping with preserved
//! `site_hints`, HTTP 404/410 `consecutive_gone` and `Answer::Gone`,
//! `CountedWork` across revisits, and zero revisit work when
//! `crawl.continuous.enabled` is false.

#![expect(
    clippy::disallowed_types,
    reason = "in-memory test adapter records state under plain locks, on no loom path"
)]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_page::page_value::BrowserPages;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::super::scripted_browser::{ScriptedBrowserPages, ScriptedPageResponse};
use super::super::{Reply, crawl_on, dependencies, engine_with, run_file, tiers};
use super::{advance, progress_matching, seed};

fn has_light_browser_build() -> bool {
    goodfetch_engine::browser_cache::Platform::current()
        .build_platform()
        .is_some_and(|platform| {
            goodfetch_fetch_tier::light_browser_pins()
                .iter()
                .any(|pin| pin.platform == Some(platform))
        })
}

struct PersistedRevisitRow {
    last_tier: Option<String>,
    signature: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    last_fetched_at: Option<i64>,
    next_visit_at: Option<i64>,
    floor_at_ms: Option<i64>,
}

#[test]
fn light_browser_revisit_persists_last_tier_skips_unchanged_strips_validators_keeps_site_hints_and_warns()
 {
    if !has_light_browser_build() {
        return;
    }
    let env = TestEnv::new();
    let html_state = Arc::new(Mutex::new(
        "<!doctype html><html><body><h1>Item</h1><p>Initial body</p></body></html>".to_owned(),
    ));
    let html_for_site = Arc::clone(&html_state);
    let scripted = Arc::new(ScriptedBrowserPages::new(move |url| {
        let mut resp = ScriptedPageResponse::html(url, 200, html_for_site.lock().unwrap().clone());
        resp.headers
            .insert("etag".to_owned(), "\"lb-v1\"".to_owned());
        resp.headers.insert(
            "last-modified".to_owned(),
            "Mon, 05 Jan 2026 08:00:00 GMT".to_owned(),
        );
        resp.headers
            .insert("cache-control".to_owned(), "max-age=60".to_owned());
        resp
    }));
    let fetch_tiers = tiers();
    fetch_tiers.open_scripted_browser(Arc::clone(&scripted) as Arc<dyn BrowserPages>);
    let engine = engine_with(fetch_tiers.clone());

    let handler_calls = Rc::new(Cell::new(0usize));
    let handler_calls_c = Rc::clone(&handler_calls);
    let mut handler = move |_: &Value| {
        handler_calls_c.set(handler_calls_c.get() + 1);
        Reply::Records(vec![json!({ "seen": handler_calls_c.get() })])
    };

    let (first_row, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "lb-revisit",
                        "seeds": [seed("https://light.test/item")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "light_browser", "light_browser": true },
                            "consent": { "handling": "off" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "conditional+signature",
                                        "on_unchanged": "skip",
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            let _ = progress_matching(
                client,
                "lb-revisit",
                |p| p["idle"] == true && !scripted.navigated_urls.lock().unwrap().is_empty(),
                &mut handler,
            )
            .await;

            // Inspect persisted row after pass 1: last_tier = light_browser,
            // signature present, etag/last_modified stripped, Cache-Control floor preserved.
            let conn = run_file(&env, "lb-revisit");
            let first_row = conn
                .query_row(
                    "SELECT last_tier, signature, etag, last_modified, last_fetched_at, next_visit_at, floor_at_ms FROM revisits",
                    [],
                    |row| {
                        Ok(PersistedRevisitRow {
                            last_tier: row.get(0)?,
                            signature: row.get(1)?,
                            etag: row.get(2)?,
                            last_modified: row.get(3)?,
                            last_fetched_at: row.get(4)?,
                            next_visit_at: row.get(5)?,
                            floor_at_ms: row.get(6)?,
                        })
                    },
                )
                .unwrap();
            drop(conn);

            // Advance 10s (< 60s Cache-Control max-age floor): site_hints must hold revisit back.
            advance(Duration::from_secs(10)).await;
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                scripted.navigated_urls.lock().unwrap().len(),
                1,
                "Cache-Control max-age=60 site hint must defer light_browser revisit beyond 5s policy interval"
            );

            // Advance past 60s floor: unchanged revisit must skip handler and warn revisit_browser_signature.
            advance(Duration::from_secs(55)).await;
            let _ = progress_matching(
                client,
                "lb-revisit",
                |p| p["idle"] == true && scripted.navigated_urls.lock().unwrap().len() >= 2,
                &mut handler,
            )
            .await;
            assert_eq!(
                handler_calls.get(),
                1,
                "unchanged light_browser revisit under on_unchanged: skip must not invoke handler"
            );

            // Change page body, advance 65s: changed revisit must invoke handler.
            *html_state.lock().unwrap() =
                "<!doctype html><html><body><h1>Item</h1><p>Updated body content</p></body></html>"
                    .to_owned();
            advance(Duration::from_secs(65)).await;
            let _ = progress_matching(
                client,
                "lb-revisit",
                |p| p["idle"] == true && scripted.navigated_urls.lock().unwrap().len() >= 3,
                &mut handler,
            )
            .await;

            let report = client
                .call("run.finish", json!({ "run_id": "lb-revisit" }), &mut handler)
                .await;
            (first_row, report)
        },
    )
    .0;

    assert_eq!(first_row.last_tier.as_deref(), Some("light_browser"));
    assert!(
        first_row
            .signature
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        "expected persisted Page signature on light_browser"
    );
    assert!(
        first_row.etag.is_none() && first_row.last_modified.is_none(),
        "light_browser must strip persisted etag/last_modified validators: etag={:?} last_modified={:?}",
        first_row.etag,
        first_row.last_modified
    );
    let fetched = first_row.last_fetched_at.expect("last_fetched_at");
    let next_due = first_row.next_visit_at.expect("next_visit_at");
    assert!(
        next_due - fetched >= 60_000,
        "expected Cache-Control max-age=60 site hint to push next_visit_at >= 60s past fetch (diff={})",
        next_due - fetched
    );
    assert!(
        first_row.floor_at_ms.is_some_and(|f| f >= fetched + 60_000),
        "expected floor_at_ms >= fetched + 60_000, got {:?}",
        first_row.floor_at_ms
    );

    assert_eq!(handler_calls.get(), 2);
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(report["result"]["requests"]["succeeded"], 1, "{report}");
    assert_eq!(report["result"]["freshness"]["unchanged"], 1, "{report}");
    assert_eq!(report["result"]["freshness"]["changed"], 1, "{report}");
    let warnings = report["result"]["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == "revisit_browser_signature"),
        "expected revisit_browser_signature warning in report: {warnings:?}"
    );
    assert!(
        fetch_tiers.table_counts().is_empty(),
        "expected zero open page table entries: {:?}",
        fetch_tiers.table_counts()
    );
}

#[test]
fn light_browser_revisit_on_unchanged_handler_invokes_handler_and_records_same_signature() {
    if !has_light_browser_build() {
        return;
    }
    let env = TestEnv::new();
    let scripted = Arc::new(ScriptedBrowserPages::new(|url| {
        ScriptedPageResponse::html(
            url,
            200,
            "<!doctype html><html><body><h1>Stable</h1><p>No changes here</p></body></html>",
        )
    }));
    let fetch_tiers = tiers();
    fetch_tiers.open_scripted_browser(Arc::clone(&scripted) as Arc<dyn BrowserPages>);
    let engine = engine_with(fetch_tiers.clone());

    let handler_calls = Rc::new(Cell::new(0usize));
    let handler_calls_c = Rc::clone(&handler_calls);
    let mut handler = move |_: &Value| {
        handler_calls_c.set(handler_calls_c.get() + 1);
        Reply::Records(vec![json!({ "call": handler_calls_c.get() })])
    };

    let (first_interval, second_interval, visits, changes) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "lb-handler",
                        "seeds": [seed("https://light.test/stable")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "light_browser", "light_browser": true },
                            "consent": { "handling": "off" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": {
                                            "kind": "adaptive",
                                            "initial": 5_000,
                                            "min": 5_000,
                                            "max": 60_000,
                                        },
                                        "change_check": "signature",
                                        "on_unchanged": "handler",
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            let _ = progress_matching(
                client,
                "lb-handler",
                |p| p["idle"] == true && handler_calls.get() >= 1,
                &mut handler,
            )
            .await;

            let conn = run_file(&env, "lb-handler");
            let first_interval: i64 = conn
                .query_row("SELECT interval_ms FROM revisits", [], |r| r.get(0))
                .unwrap();
            drop(conn);

            advance(Duration::from_millis(
                u64::try_from(first_interval).unwrap() + 1_000,
            ))
            .await;
            let _ = progress_matching(
                client,
                "lb-handler",
                |p| p["idle"] == true && handler_calls.get() >= 2,
                &mut handler,
            )
            .await;

            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "lb-handler" }),
                    &mut handler,
                )
                .await;
            assert_eq!(report["result"]["lifecycle"], "finished", "{report}");

            let conn = run_file(&env, "lb-handler");
            let (second_interval, visits, changes): (i64, i64, i64) = conn
                .query_row(
                    "SELECT interval_ms, visits, changes FROM revisits",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            (first_interval, second_interval, visits, changes)
        },
    )
    .0;

    assert_eq!(
        handler_calls.get(),
        2,
        "on_unchanged: handler must invoke handler"
    );
    assert_eq!(visits, 2, "expected 2 visits");
    assert_eq!(
        changes, 1,
        "unchanged light_browser revisit under on_unchanged: handler must record SameSignature (changes stays 1)"
    );
    assert!(
        second_interval > first_interval,
        "adaptive revisit interval must grow after SameSignature: first={first_interval}, second={second_interval}"
    );
    assert!(fetch_tiers.table_counts().is_empty());
}

#[test]
fn light_browser_revisit_404_and_410_advance_consecutive_gone_and_end_gone() {
    if !has_light_browser_build() {
        return;
    }
    let env = TestEnv::new();
    let once_hits = Arc::new(AtomicUsize::new(0));
    let twice_hits = Arc::new(AtomicUsize::new(0));
    let once_c = Arc::clone(&once_hits);
    let twice_c = Arc::clone(&twice_hits);

    let scripted = Arc::new(ScriptedBrowserPages::new(move |url| {
        if url.ends_with("/gone-once") {
            let n = once_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ScriptedPageResponse::html(url, 200, "<html><body><h1>Alive</h1></body></html>")
            } else {
                ScriptedPageResponse::html(url, 410, "<html><body>Gone</body></html>")
            }
        } else {
            let n = twice_c.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => {
                    ScriptedPageResponse::html(url, 200, "<html><body><h1>Alive</h1></body></html>")
                }
                1 => ScriptedPageResponse::html(url, 404, "<html><body>Not found</body></html>"),
                _ => ScriptedPageResponse::html(url, 410, "<html><body>Gone</body></html>"),
            }
        }
    }));
    let fetch_tiers = tiers();
    fetch_tiers.open_scripted_browser(Arc::clone(&scripted) as Arc<dyn BrowserPages>);
    let engine = engine_with(fetch_tiers.clone());

    let handler_calls = Rc::new(Cell::new(0usize));
    let handler_calls_c = Rc::clone(&handler_calls);
    let mut handler = move |_: &Value| {
        handler_calls_c.set(handler_calls_c.get() + 1);
        Reply::Records(vec![json!({ "ok": true })])
    };

    let (mid_gone_streak, outcomes, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "lb-gone",
                        "seeds": [
                            { "url": "https://light.test/gone-once", "label": "once" },
                            { "url": "https://light.test/gone-twice", "label": "twice" },
                        ],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "light_browser", "light_browser": true },
                            "consent": { "handling": "off" },
                        },
                        "labels": {
                            "once": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "gone_after": 1,
                                        "on_error": 5_000,
                                    }
                                }
                            },
                            "twice": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "gone_after": 2,
                                        "on_error": 5_000,
                                    }
                                }
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            // Initial visits settle.
            let _ = progress_matching(
                client,
                "lb-gone",
                |p| p["idle"] == true && handler_calls.get() == 2,
                &mut handler,
            )
            .await;

            // First revisit: /gone-once gets 410 -> gone; /gone-twice gets 404 -> streak 1/2.
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "lb-gone",
                |p| {
                    p["idle"] == true
                        && once_hits.load(Ordering::SeqCst) >= 2
                        && twice_hits.load(Ordering::SeqCst) >= 2
                },
                &mut handler,
            )
            .await;

            let conn = run_file(&env, "lb-gone");
            let mid_gone_streak: i64 = conn
                .query_row(
                    "SELECT consecutive_gone FROM revisits WHERE identity = 'https://light.test/gone-twice'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);

            // Second revisit for /gone-twice: gets 410 -> streak 2/2 -> gone.
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "lb-gone",
                |p| p["idle"] == true && twice_hits.load(Ordering::SeqCst) >= 3,
                &mut handler,
            )
            .await;

            // Further clock advance triggers no more visits.
            advance(Duration::from_secs(30)).await;
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }

            let outcomes = client
                .call("run.outcomes", json!({ "run_id": "lb-gone" }), &mut handler)
                .await;
            let report = client
                .call("run.finish", json!({ "run_id": "lb-gone" }), &mut handler)
                .await;
            (mid_gone_streak, outcomes, report)
        },
    )
    .0;

    assert_eq!(
        mid_gone_streak, 1,
        "first 404 must record consecutive_gone = 1"
    );
    assert_eq!(
        handler_calls.get(),
        2,
        "404/410 revisits must never invoke the handler"
    );
    assert_eq!(once_hits.load(Ordering::SeqCst), 2);
    assert_eq!(twice_hits.load(Ordering::SeqCst), 3);
    let gone_count = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["kind"] == "gone")
        .count();
    assert_eq!(gone_count, 2, "both URLs must end gone: {outcomes}");
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert!(fetch_tiers.table_counts().is_empty());
}

#[test]
fn light_browser_revisit_counted_work_holds_across_three_revisits_and_batch_has_zero_revisit_work()
{
    if !has_light_browser_build() {
        return;
    }

    // Part 1: Continuous crawl over 1 initial visit + 3 unchanged revisits (4 total visits).
    let env = TestEnv::new();
    let scripted = Arc::new(ScriptedBrowserPages::new(|url| {
        ScriptedPageResponse::html(
            url,
            200,
            "<!doctype html><html><body><h1>Article</h1><p>Constant text</p></body></html>",
        )
    }));
    let fetch_tiers = tiers();
    fetch_tiers.open_scripted_browser(Arc::clone(&scripted) as Arc<dyn BrowserPages>);
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine_with(fetch_tiers.clone()).with_metrics(metrics);

    let calls = Rc::new(Cell::new(0usize));
    let calls_c = Rc::clone(&calls);
    let mut handler = move |_: &Value| {
        calls_c.set(calls_c.get() + 1);
        Reply::Records(Vec::new())
    };

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "lb-work",
                        "seeds": [seed("https://light.test/article")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "light_browser", "light_browser": true },
                            "consent": { "handling": "off" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "signature",
                                        "on_unchanged": "skip",
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            for expected_visits in 1..=4 {
                if expected_visits > 1 {
                    advance(Duration::from_secs(6)).await;
                }
                let _ = progress_matching(
                    client,
                    "lb-work",
                    |p| {
                        p["idle"] == true
                            && scripted.navigated_urls.lock().unwrap().len() >= expected_visits
                    },
                    &mut handler,
                )
                .await;
            }

            client
                .call("run.finish", json!({ "run_id": "lb-work" }), &mut handler)
                .await
        },
    )
    .0;

    let total_visits = scripted.navigated_urls.lock().unwrap().len() as u64;
    assert_eq!(total_visits, 4, "expected 1 initial + 3 revisits");
    assert_eq!(calls.get(), 1, "3 unchanged revisits must skip handler");
    assert_eq!(report["result"]["requests"]["unchanged"], 1, "{report}");
    assert_eq!(report["result"]["freshness"]["unchanged"], 3, "{report}");
    assert!(
        work.read(Row::PageParses) <= total_visits,
        "F1.parses={} exceeded 1/visit ({total_visits})",
        work.read(Row::PageParses)
    );
    assert!(
        work.read(Row::PageReadabilityRuns) <= total_visits,
        "F1.readability_runs={} exceeded 1/visit ({total_visits})",
        work.read(Row::PageReadabilityRuns)
    );
    assert!(
        work.read(Row::PageAnalysisHandoffs) <= total_visits,
        "F1.analysis_handoffs={} exceeded 1/visit ({total_visits})",
        work.read(Row::PageAnalysisHandoffs)
    );
    assert!(
        work.read(Row::PageParses) >= 1,
        "expected real browser_signature parsing on Continuous light_browser visits"
    );
    assert!(fetch_tiers.table_counts().is_empty());

    // Part 2: Batch crawl (crawl.continuous.enabled: false) must do ZERO revisit work.
    let batch_env = TestEnv::new();
    let batch_scripted = Arc::new(ScriptedBrowserPages::new(|url| {
        ScriptedPageResponse::html(
            url,
            200,
            "<!doctype html><html><body><h1>Batch</h1><p>No revisit</p></body></html>",
        )
    }));
    let batch_tiers = tiers();
    batch_tiers.open_scripted_browser(Arc::clone(&batch_scripted) as Arc<dyn BrowserPages>);
    let batch_metrics = Metrics::none();
    let batch_work = batch_metrics.counted_work().clone();
    let batch_engine = engine_with(batch_tiers.clone()).with_metrics(batch_metrics);

    let batch_report = crawl_on(
        &batch_engine,
        || dependencies(&batch_env, RunStateOptions::default()),
        async |client| {
            let mut batch_handler = |_: &Value| Reply::Records(vec![json!({ "ok": true })]);
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "lb-batch",
                        "seeds": [seed("https://light.test/batch")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": false } },
                            "fetch": { "tier": "light_browser", "light_browser": true },
                            "consent": { "handling": "off" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "signature",
                                        "on_unchanged": "skip",
                                    }
                                }
                            }
                        },
                    }),
                    &mut batch_handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "lb-batch" }),
                    &mut batch_handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(
        batch_report["result"]["lifecycle"], "finished",
        "{batch_report}"
    );
    assert_eq!(
        batch_work.read(Row::PageParses),
        0,
        "batch light_browser crawl must run zero signature parses"
    );
    assert_eq!(
        batch_work.read(Row::PageReadabilityRuns),
        0,
        "batch light_browser crawl must run zero readability runs"
    );
    assert_eq!(
        batch_work.read(Row::PageAnalysisHandoffs),
        0,
        "batch light_browser crawl must run zero analysis handoffs"
    );
    let conn = run_file(&batch_env, "lb-batch");
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM revisits", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "batch crawl must write zero revisits rows");
    assert!(batch_tiers.table_counts().is_empty());
}
