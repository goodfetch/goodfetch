//! Analysis pending-byte accounting and budget tests (spec #2194; #3244–#3249)
//! through the engine's public interface over the in-memory network on the
//! paused clock.

use goodfetch_engine::metrics::{METER, Metrics};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_ANALYSIS_MAX_PENDING_BYTES, DEFAULT_ANALYSIS_MAX_PENDING_BYTES,
};
use goodfetch_test_support::TestEnv;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use serde_json::{Value, json};

use super::{PANICS, Reply, crawl_on, dependencies, engine_with};

/// A 1 KiB HTML body served by the in-memory site so pending-byte assertions
/// check exact, non-trivial byte counts.
fn html_of_size(size: usize) -> String {
    let head = "<!doctype html><html><body><p>";
    let tail = "</p></body></html>";
    let pad = size.saturating_sub(head.len() + tail.len());
    format!("{head}{}{tail}", "a".repeat(pad))
}

fn value_of(registry: &prometheus::Registry, name: &str) -> Option<f64> {
    registry
        .gather()
        .iter()
        .find(|family| family.name() == name)
        .and_then(|family| family.get_metric().first())
        .map(|metric| {
            if name.ends_with("_total") {
                metric.get_counter().get_value()
            } else {
                metric.get_gauge().get_value()
            }
        })
}

fn metered_site(
    serve: impl Fn(&goodfetch_frontier::Url) -> Page + Send + Sync + 'static,
) -> (
    goodfetch_engine::Engine,
    prometheus::Registry,
    SdkMeterProvider,
) {
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let tiers = MemorySite::new(serve).tiers();
    (
        engine_with(tiers).with_metrics(Metrics::new(&provider.meter(METER))),
        registry,
        provider,
    )
}

/// Every end of an attempt (success, handler error, Block, lost Lease, panic
/// of the attempt's task) returns its pending bytes to 0, and the peak metric
/// reports the highest pending bytes observed (#3244).
///
/// Covers: setting:crawl.analysis.max_pending_bytes, operation:crawl.start
#[test]
fn every_end_of_an_attempt_returns_its_pending_bytes_to_zero() {
    let env = TestEnv::new();
    let body = html_of_size(2_048);
    let body_len = body.len() as f64;
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |url| {
        if url.path() == PANICS {
            panic!("test panic inside attempt fetch");
        }
        Page::html(body_for_site.clone())
    });

    let mut during = Vec::new();
    crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "ends",
                        "seeds": [
                            { "url": "https://shop.test/ok", "label": "page" },
                            { "url": "https://shop.test/err", "label": "page" },
                            { "url": "https://shop.test/block", "label": "page" },
                            { "url": "https://shop.test/lost", "label": "page" },
                            { "url": format!("https://shop.test{PANICS}"), "label": "page" },
                        ],
                        "settings": {
                            "crawl": {
                                "handler": { "concurrency": 1 },
                                "retry": {
                                    "max": 0,
                                    "handler_failed": false,
                                    "engine_panicked": false,
                                },
                            },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                during.push(value_of(
                    &registry,
                    "goodfetch_crawl_analysis_pending_bytes_bytes",
                ));
                let url = params["crawl_request"]["url"].as_str().unwrap_or("");
                if url.ends_with("/ok") {
                    Reply::Records(vec![json!({ "ok": true })])
                } else if url.ends_with("/err") {
                    Reply::Fails("handler_failed", false)
                } else if url.ends_with("/block") {
                    Reply::Blocked("captcha")
                } else {
                    // Lost Lease: never answers until the lease expires.
                    Reply::Silent
                }
            };
            client
                .call("run.finish", json!({ "run_id": "ends" }), &mut handler)
                .await
        },
    );

    assert_eq!(
        during.len(),
        4,
        "expected 4 handled attempts, got {during:?}"
    );
    for observed in &during {
        assert_eq!(
            *observed,
            Some(body_len),
            "pending bytes must equal the body length while the handler holds the page"
        );
    }
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0),
        "pending bytes must return to 0 after every attempt end"
    );
    assert_eq!(
        value_of(
            &registry,
            "goodfetch_crawl_analysis_pending_bytes_peak_bytes"
        ),
        Some(body_len),
        "peak pending bytes must report the highest value observed"
    );
}

/// Aborting a Run while a page is served returns its pending bytes to 0 (#3244).
///
/// Covers: setting:crawl.analysis.max_pending_bytes, operation:run.abort
#[test]
fn aborting_a_run_while_a_page_is_served_returns_pending_bytes_to_zero() {
    let env = TestEnv::new();
    let body = html_of_size(3_072);
    let body_len = body.len() as f64;
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |_| Page::html(body_for_site.clone()));

    let during = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "cancel-bytes",
                        "seeds": [{ "url": "https://shop.test/page/1", "label": "page" }],
                        "settings": { "crawl": { "handler": { "concurrency": 1 } } },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            while client.handled.is_empty() {
                let message = client
                    .next()
                    .await
                    .expect("engine closed before delivering handler request");
                let _ = client
                    .dispatch_engine_message(message, &mut |_| Reply::Silent)
                    .await;
            }
            let during = value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes");
            let _ = client
                .call(
                    "run.abort",
                    json!({ "run_id": "cancel-bytes" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            during
        },
    )
    .0;

    assert_eq!(during, Some(body_len));
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0)
    );
    assert_eq!(
        value_of(
            &registry,
            "goodfetch_crawl_analysis_pending_bytes_peak_bytes"
        ),
        Some(body_len)
    );
}

/// `crawl.analysis.max_pending_bytes` defaults to 16 MiB, accepts unset
/// (`null`), rejects invalid values, is locked by Operator policy, and carries
/// spec #2194's explain description (#3244).
///
/// Covers: setting:crawl.analysis.max_pending_bytes, operation:config.explain, error:setting_invalid, error:setting_locked
#[test]
fn max_pending_bytes_is_validated_layered_locked_and_explained() {
    assert!(
        CRAWL_ANALYSIS_MAX_PENDING_BYTES
            .description
            .contains("requests already started still finish")
            && CRAWL_ANALYSIS_MAX_PENDING_BYTES
                .description
                .contains("counts the bytes of bodies only"),
        "description must match spec #2194: {}",
        CRAWL_ANALYSIS_MAX_PENDING_BYTES.description
    );

    let env = TestEnv::new();
    let (by_default, unset, invalid) = crawl_on(
        &super::engine(),
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let by_default = client
                .call(
                    "config.explain",
                    json!({ "keys": ["crawl.analysis.max_pending_bytes"] }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let unset = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["crawl.analysis.max_pending_bytes"],
                        "settings": { "crawl": { "analysis": { "max_pending_bytes": null } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let invalid = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "invalid-budget",
                        "seeds": [{ "url": "https://shop.test/page/1", "label": "page" }],
                        "settings": { "crawl": { "analysis": { "max_pending_bytes": "not-a-number" } } },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (by_default, unset, invalid)
        },
    )
    .0;

    assert_eq!(
        by_default["result"]["settings"][0]["value"],
        json!(DEFAULT_ANALYSIS_MAX_PENDING_BYTES),
        "{by_default}"
    );
    assert_eq!(
        by_default["result"]["settings"][0]["layer"],
        json!("default"),
        "{by_default}"
    );
    assert_eq!(
        unset["result"]["settings"][0]["value"],
        Value::Null,
        "{unset}"
    );
    assert_eq!(
        unset["result"]["settings"][0]["layer"],
        json!("run"),
        "{unset}"
    );
    assert_eq!(
        invalid["error"]["data"]["code"],
        json!("setting_invalid"),
        "{invalid}"
    );

    // Operator policy locks `crawl.analysis.max_pending_bytes`: config.explain
    // reports the lock and a crawl trying to override it is refused with
    // `setting_locked`.
    let locked_env = TestEnv::new();
    let per_major = locked_env.home().join("1");
    std::fs::create_dir_all(&per_major).unwrap();
    std::fs::write(
        per_major.join("operator-policy.toml"),
        "version = \"0.1\"\n\n[lock.crawl.analysis]\nmax_pending_bytes = 4096\n",
    )
    .unwrap();
    let (explained_locked, refused_locked) = crawl_on(
        &super::engine(),
        || dependencies(&locked_env, RunStateOptions::default()),
        async |client| {
            let explained = client
                .call(
                    "config.explain",
                    json!({ "keys": ["crawl.analysis.max_pending_bytes"] }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let refused = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "locked-budget",
                        "seeds": [{ "url": "https://shop.test/page/1", "label": "page" }],
                        "settings": { "crawl": { "analysis": { "max_pending_bytes": 8192 } } },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (explained, refused)
        },
    )
    .0;
    assert_eq!(
        explained_locked["result"]["settings"][0]["value"],
        json!(4096),
        "{explained_locked}"
    );
    assert_eq!(
        explained_locked["result"]["settings"][0]["locked_by"],
        json!("operator_policy"),
        "{explained_locked}"
    );
    assert_eq!(
        refused_locked["error"]["data"]["code"],
        json!("setting_locked"),
        "{refused_locked}"
    );
}

/// Past `crawl.analysis.max_pending_bytes`, no new Lease is issued while
/// fetched pages wait for analysis/handlers; `run.progress` reports
/// `analysis_pending_bytes`, `goodfetch.crawl.analysis_held_seconds` counts
/// time spent held, and releasing held handlers lets the remaining pages
/// proceed (#3245).
///
/// Covers: setting:crawl.analysis.max_pending_bytes, operation:crawl.start, operation:run.progress
#[test]
fn past_max_pending_bytes_no_new_lease_is_issued_until_handlers_catch_up() {
    let env = TestEnv::new();
    let body = html_of_size(2_048);
    let body_len = body.len() as u64;
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |_| Page::html(body_for_site.clone()));

    let (held_before_release, progress_while_held, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "budget-gate-2",
                        "seeds": [
                            { "url": "https://shop.test/page/1", "label": "page" },
                            { "url": "https://shop.test/page/2", "label": "page" },
                        ],
                        "settings": {
                            "crawl": {
                                "handler": { "concurrency": 4 },
                                "analysis": { "max_pending_bytes": 3_072 },
                            },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            while client.handled.len() < 2 {
                let message = client.next().await.expect("engine closed early");
                let _ = client
                    .dispatch_engine_message(message, &mut |_| Reply::Silent)
                    .await;
            }
            assert_eq!(
                value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
                Some((body_len * 2) as f64)
            );
            // Add two more seeds while pending == 4096 >= 3072.
            for url in ["https://shop.test/page/3", "https://shop.test/page/4"] {
                let added = client
                    .call(
                        "run.add_seed",
                        json!({
                            "run_id": "budget-gate-2",
                            "seed": { "url": url, "label": "page" },
                        }),
                        &mut |_| Reply::Silent,
                    )
                    .await;
                assert!(added["result"].is_object(), "run.add_seed failed: {added}");
            }
            // Advance paused clock by 5 seconds while held back by budget.
            tokio::time::advance(std::time::Duration::from_secs(5)).await;
            tokio::task::yield_now().await;
            let progress = client
                .call(
                    "run.progress",
                    json!({ "run_id": "budget-gate-2" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let held_count = client.handled.len();
            // Answer the 2 held handlers so pending bytes drops to 0.
            let held_ids: Vec<Value> = client.silent.drain(..).collect();
            for id in held_ids {
                client
                    .send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "budget-gate-2" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            (held_count, progress, report)
        },
    )
    .0;

    assert_eq!(
        held_before_release, 2,
        "no 3rd or 4th Lease may be issued while pending bytes (4096) >= budget (3072)"
    );
    let waiting = progress_while_held["result"]["waiting"]
        .as_array()
        .expect("waiting array");
    assert!(
        waiting
            .iter()
            .any(|group| group["reason"] == json!("analysis_pending_bytes")),
        "expected analysis_pending_bytes in waiting groups: {progress_while_held}"
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        report["result"]["requests"]["succeeded"],
        json!(4),
        "{report}"
    );
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0)
    );
    let held_secs = value_of(
        &registry,
        "goodfetch_crawl_analysis_held_seconds_seconds_total",
    )
    .or_else(|| value_of(&registry, "goodfetch_crawl_analysis_held_seconds_total"))
    .unwrap_or(0.0);
    assert!(
        held_secs >= 5.0,
        "expected analysis_held_seconds >= 5.0, got {held_secs} (metrics: {:?})",
        registry
            .gather()
            .iter()
            .map(prometheus::proto::MetricFamily::name)
            .collect::<Vec<_>>()
    );
}

/// Under `waiting`, a body larger than `crawl.analysis.max_pending_bytes` still
/// goes through when nothing is pending and nothing is in flight (#3245).
///
/// Covers: setting:crawl.analysis.max_pending_bytes, operation:crawl.start
#[test]
fn a_body_larger_than_max_pending_bytes_still_goes_through_when_idle() {
    let env = TestEnv::new();
    let body = html_of_size(4_096);
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |_| Page::html(body_for_site.clone()));

    let (during_first, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "oversized",
                        "seeds": [
                            { "url": "https://shop.test/big/1", "label": "page" },
                            { "url": "https://shop.test/big/2", "label": "page" },
                        ],
                        "settings": {
                            "crawl": {
                                "handler": { "concurrency": 4 },
                                "analysis": { "max_pending_bytes": 0 },
                            },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            while client.handled.is_empty() {
                let message = client.next().await.expect("engine closed early");
                let _ = client
                    .dispatch_engine_message(message, &mut |_| Reply::Silent)
                    .await;
            }
            tokio::time::advance(std::time::Duration::from_millis(100)).await;
            tokio::task::yield_now().await;
            let during_first = client.handled.len();
            // Answer the first oversized page; once idle, the second must go through.
            for id in client.silent.drain(..).collect::<Vec<_>>() {
                client
                    .send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            let report = client
                .call("run.finish", json!({ "run_id": "oversized" }), &mut |_| {
                    Reply::Records(vec![json!({ "ok": true })])
                })
                .await;
            (during_first, report)
        },
    )
    .0;

    assert_eq!(
        during_first, 1,
        "at budget=0 only one oversized page at a time may go through via stall bypass"
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        report["result"]["requests"]["succeeded"],
        json!(2),
        "{report}"
    );
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0)
    );
}

/// Unsetting `crawl.analysis.max_pending_bytes` (`null`) reproduces today's
/// handler-concurrency-only bound (#3244, #3245).
///
/// Covers: setting:crawl.analysis.max_pending_bytes, operation:crawl.start
#[test]
fn unset_max_pending_bytes_reproduces_today_behaviour() {
    let env = TestEnv::new();
    let body = html_of_size(4_096);
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |_| Page::html(body_for_site.clone()));

    let (concurrent, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "unset-budget",
                        "seeds": [
                            { "url": "https://shop.test/p/1", "label": "page" },
                            { "url": "https://shop.test/p/2", "label": "page" },
                            { "url": "https://shop.test/p/3", "label": "page" },
                            { "url": "https://shop.test/p/4", "label": "page" },
                        ],
                        "settings": {
                            "crawl": {
                                "handler": { "concurrency": 4 },
                                "analysis": { "max_pending_bytes": null },
                            },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            while client.handled.len() < 4 {
                let message = client.next().await.expect("engine closed early");
                let _ = client
                    .dispatch_engine_message(message, &mut |_| Reply::Silent)
                    .await;
            }
            let concurrent = client.handled.len();
            for id in client.silent.drain(..).collect::<Vec<_>>() {
                client
                    .send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "unset-budget" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            (concurrent, report)
        },
    )
    .0;

    assert_eq!(concurrent, 4);
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        value_of(
            &registry,
            "goodfetch_crawl_analysis_pending_bytes_peak_bytes"
        ),
        Some((4_096 * 4) as f64)
    );
}
