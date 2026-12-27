//! Analysis pending-byte accounting and budget tests (spec #2194; #3244–#3249)
//! through the engine's public interface over the in-memory network on the
//! paused clock.
#![expect(
    clippy::cast_precision_loss,
    reason = "small exact test byte counts compared against Prometheus f64 gauge values"
)]
#![expect(
    clippy::disallowed_types,
    reason = "test transport fixtures coordinate mock responses on the test runtime"
)]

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

use super::{
    PANICS, Reply, answer_all, crawl, crawl_on, default_dependencies, dependencies, engine_with,
    seeds,
};

/// Covers: `operation:run.retry_failed`, `setting:crawl.analysis.budget_scope`, `error:setting_invalid`
#[test]
fn a_retry_with_an_insufficient_analysis_budget_leaves_the_epoch_and_failed_work_untouched() {
    let env = TestEnv::new();
    let id = json!({ "run_id": "retry-budget" });
    crawl(
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "retry-budget", "seeds": seeds(1), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let finished = client
                .call("run.finish", id.clone(), &mut |_| {
                    Reply::Fails("handler_failed", false)
                })
                .await;
            assert_eq!(finished["result"]["lifecycle"], "finished");
            let refused = client
                .call(
                    "run.retry_failed",
                    json!({
                        "run_id": "retry-budget",
                        "settings": { "crawl": { "analysis": { "budget_scope": "all_bodies" } } }
                    }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(
                refused["error"]["data"]["code"], "setting_invalid",
                "{refused}"
            );
            let progress = client
                .call("run.progress", id.clone(), &mut answer_all)
                .await;
            assert_eq!(progress["result"]["epoch"], 1, "{progress}");
            assert_eq!(progress["result"]["lifecycle"], "finished");
            let retried = client.call("run.retry_failed", id, &mut answer_all).await;
            assert_eq!(retried["result"]["readmitted"], 1, "{retried}");
        },
    );
}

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
/// Covers: `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
#[test]
fn every_end_of_an_attempt_returns_its_pending_bytes_to_zero() {
    let env = TestEnv::new();
    let body = html_of_size(2_048);
    let body_len = body.len() as f64;
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |url| {
        assert!(url.path() != PANICS, "test panic inside attempt fetch");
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
/// Covers: `setting:crawl.analysis.max_pending_bytes`, `operation:run.abort`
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
/// Covers: `setting:crawl.analysis.max_pending_bytes`, `operation:config.explain`, `error:setting_invalid`, `error:setting_locked`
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
/// Covers: `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`, `operation:run.progress`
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
            let held_ids: Vec<Value> = std::mem::take(&mut client.silent);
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
/// Covers: `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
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
            for id in std::mem::take(&mut client.silent) {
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
/// Covers: `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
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
            for id in std::mem::take(&mut client.silent) {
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
        Some(f64::from(4_096 * 4))
    );
}

/// `crawl.analysis.budget_scope` defaults to `waiting`, is validated, layered,
/// locked, explained (showing `"at most N requests download at once"` under
/// `all_bodies`), and refuses invalid `all_bodies` combinations at crawl start
/// naming both settings and their layers (#3247).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:config.explain`, `operation:crawl.start`, `error:setting_invalid`, `error:setting_locked`
#[test]
fn all_bodies_is_validated_layered_locked_explained_and_refuses_invalid_combinations() {
    let env = TestEnv::new();
    let (engine, _registry, _provider) = metered_site(|_| Page::html("<html></html>"));
    let (
        default_explain,
        all_bodies_explain,
        invalid_choice,
        alone_at_defaults,
        body_gt_budget,
        unset_budget,
    ) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let default_explain = client
                .call(
                    "config.explain",
                    json!({ "keys": ["crawl.analysis.budget_scope"] }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let all_bodies_explain = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["crawl.analysis.budget_scope"],
                        "settings": {
                            "crawl": {
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": 16_384,
                                },
                            },
                            "network": { "max_body_size": 4_096 },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let invalid_choice = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["crawl.analysis.budget_scope"],
                        "settings": {
                            "crawl": { "analysis": { "budget_scope": "guessed" } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let alone_at_defaults = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-defaults",
                        "seeds": [{ "url": "https://shop.test/p1", "label": "page" }],
                        "settings": {
                            "crawl": { "analysis": { "budget_scope": "all_bodies" } },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let body_gt_budget = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-body-gt-budget",
                        "seeds": [{ "url": "https://shop.test/p1", "label": "page" }],
                        "settings": {
                            "crawl": {
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": 4_096,
                                },
                            },
                            "network": { "max_body_size": 8_192 },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let unset_budget = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-unset-budget",
                        "seeds": [{ "url": "https://shop.test/p1", "label": "page" }],
                        "settings": {
                            "crawl": {
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": null,
                                },
                            },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (
                default_explain,
                all_bodies_explain,
                invalid_choice,
                alone_at_defaults,
                body_gt_budget,
                unset_budget,
            )
        },
    )
    .0;

    // Default value and note behavior.
    let default_entry = &default_explain["result"]["settings"][0];
    assert_eq!(default_entry["value"], json!("waiting"));
    assert_eq!(default_entry["layer"], json!("default"));
    assert!(default_entry.get("note").is_none());

    let explained_entry = &all_bodies_explain["result"]["settings"][0];
    assert_eq!(explained_entry["value"], json!("all_bodies"));
    assert_eq!(explained_entry["layer"], json!("run"));
    assert_eq!(
        explained_entry["note"],
        json!("at most 4 requests download at once"),
        "{explained_entry}"
    );

    // Invalid choice value refused.
    assert_eq!(
        invalid_choice["error"]["data"]["code"],
        json!("setting_invalid"),
        "{invalid_choice}"
    );

    // Setting `all_bodies` alone at catalog defaults (64 MiB > 16 MiB) refused.
    assert_eq!(
        alone_at_defaults["error"]["data"]["code"],
        json!("setting_invalid"),
        "{alone_at_defaults}"
    );
    let msg_defaults = alone_at_defaults["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        msg_defaults.contains("crawl.analysis.budget_scope")
            && msg_defaults.contains("network.max_body_size")
            && msg_defaults.contains("crawl.analysis.max_pending_bytes")
            && msg_defaults.contains("run")
            && msg_defaults.contains("default"),
        "expected both settings and their layers in refusal: {msg_defaults}"
    );

    // Explicit `network.max_body_size` > `crawl.analysis.max_pending_bytes` refused.
    assert_eq!(
        body_gt_budget["error"]["data"]["code"],
        json!("setting_invalid"),
        "{body_gt_budget}"
    );
    let msg_gt = body_gt_budget["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        msg_gt.contains("network.max_body_size")
            && msg_gt.contains("crawl.analysis.max_pending_bytes")
            && msg_gt.contains("run"),
        "expected both settings and their layers in refusal: {msg_gt}"
    );

    // `all_bodies` with unset budget refused.
    assert_eq!(
        unset_budget["error"]["data"]["code"],
        json!("setting_invalid"),
        "{unset_budget}"
    );
    let msg_unset = unset_budget["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        msg_unset.contains("crawl.analysis.budget_scope")
            && msg_unset.contains("crawl.analysis.max_pending_bytes")
            && msg_unset.contains("run"),
        "expected both settings and their layers in refusal: {msg_unset}"
    );

    // Operator policy locks `crawl.analysis.budget_scope`.
    let locked_env = TestEnv::new();
    let policy_path = locked_env.home().join("1").join("operator-policy.toml");
    std::fs::create_dir_all(policy_path.parent().expect("policy parent")).unwrap();
    std::fs::write(
        &policy_path,
        "version = \"0.1\"\n\n[lock.crawl.analysis]\nbudget_scope = \"all_bodies\"\n",
    )
    .unwrap();
    let (locked_engine, _locked_registry, _locked_provider) =
        metered_site(|_| Page::html("<html></html>"));
    let (locked_explain, locked_override) = crawl_on(
        &locked_engine,
        || dependencies(&locked_env, RunStateOptions::default()),
        async |client| {
            let explain = client
                .call(
                    "config.explain",
                    json!({ "keys": ["crawl.analysis.budget_scope"] }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let overridden = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["crawl.analysis.budget_scope"],
                        "settings": {
                            "crawl": { "analysis": { "budget_scope": "waiting" } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (explain, overridden)
        },
    )
    .0;

    assert_eq!(
        locked_explain["result"]["settings"][0]["value"],
        json!("all_bodies")
    );
    assert_eq!(
        locked_explain["result"]["settings"][0]["locked_by"],
        json!("operator_policy")
    );
    assert_eq!(
        locked_override["error"]["data"]["code"],
        json!("setting_locked"),
        "{locked_override}"
    );
}

/// Under `all_bodies` with a budget of 4 × `network.max_body_size` and pages of
/// `network.max_body_size`, at most 4 requests run at once while handlers hold,
/// pending bytes never exceed the budget, and the peak reads at most the budget
/// (#3247).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
#[test]
fn all_bodies_bounds_pending_bytes_and_in_flight_requests_to_budget() {
    let env = TestEnv::new();
    let max_body: usize = 4_096;
    let budget = (max_body * 4) as u64;
    let body = html_of_size(max_body);
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |_| Page::html(body_for_site.clone()));
    let (max_concurrent, max_pending_seen, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let seeds: Vec<_> = (1..=8)
                .map(|i| json!({ "url": format!("https://shop.test/p{i}"), "label": "page" }))
                .collect();
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-4x",
                        "seeds": seeds,
                        "settings": {
                            "crawl": {
                                "handler": { "concurrency": 16 },
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": budget,
                                },
                            },
                            "network": { "max_body_size": max_body },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            while client.handled.len() < 4 {
                let message = client.next().await.expect("engine closed early");
                let _ = client
                    .dispatch_engine_message(message, &mut |_| Reply::Silent)
                    .await;
            }
            // Poll `client.next()` across 200 ms of paused clock to prove no 5th
            // `crawl_request.handle` arrives while 4 handlers hold.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, client.next()).await {
                    Ok(Some(message)) => {
                        let _ = client
                            .dispatch_engine_message(message, &mut |_| Reply::Silent)
                            .await;
                        assert_eq!(
                            client.handled.len(),
                            4,
                            "a 5th crawl_request.handle arrived while 4 handlers held"
                        );
                    }
                    Ok(None) => panic!("engine closed early while 4 handlers held"),
                    Err(_) => break,
                }
            }
            let concurrent_while_held = client.handled.len();
            let pending_while_held =
                value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes").unwrap_or(0.0);

            // Release all 4 held handlers and let the remaining 4 finish.
            for id in std::mem::take(&mut client.silent) {
                client
                    .send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "all-bodies-4x" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            (concurrent_while_held, pending_while_held, report)
        },
    )
    .0;

    assert_eq!(
        max_concurrent, 4,
        "at most 4 requests may be active at budget = 4 * max_body_size"
    );
    assert!(
        max_pending_seen <= budget as f64,
        "pending bytes exceeded budget: {max_pending_seen} > {budget}"
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0)
    );
    let peak = value_of(
        &registry,
        "goodfetch_crawl_analysis_pending_bytes_peak_bytes",
    )
    .expect("peak gauge recorded");
    assert!(
        peak <= budget as f64,
        "peak metric must be at most budget ({budget}), got {peak}"
    );
}

fn counted(registry: &prometheus::Registry, shared_path: &str, work: &str) -> Option<f64> {
    registry
        .gather()
        .iter()
        .find(|family| family.name() == "goodfetch_counted_work_total")?
        .get_metric()
        .iter()
        .find(|metric| {
            let labelled = |name: &str, value: &str| {
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.name() == name && label.value() == value)
            };
            labelled("shared_path", shared_path) && labelled("work", work)
        })
        .map(|metric| metric.get_counter().get_value())
}

/// Deterministic gated transport for paused-clock `all_bodies` wake and hedge
/// proofs: records every sent hop path and holds each response on a per-send
/// channel until the test releases it, then delegates to `inner`.
struct GatedTransport {
    inner: MemorySite,
    sent: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    gates: std::sync::Arc<
        std::sync::Mutex<std::collections::VecDeque<tokio::sync::oneshot::Receiver<()>>>,
    >,
    notify_sent: std::sync::Arc<tokio::sync::Notify>,
}

impl goodfetch_fetch_tier::Transport for GatedTransport {
    fn send<'a>(
        &'a self,
        hop: &'a goodfetch_fetch_tier::Hop,
        reuse: goodfetch_fetch_tier::Reuse,
    ) -> goodfetch_fetch_tier::Sending<'a, goodfetch_fetch_tier::Sent> {
        let path = hop.url.path().to_owned();
        if path == "/robots.txt" {
            return self.inner.send(hop, reuse);
        }
        let gate = {
            self.sent.lock().unwrap().push(path);
            self.notify_sent.notify_waiters();
            self.gates.lock().unwrap().pop_front()
        };
        Box::pin(async move {
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            self.inner.send(hop, reuse).await
        })
    }
}

/// On the paused clock, under `all_bodies` with a budget of 4 ×
/// `network.max_body_size`, pages of a quarter of the per-body limit, and
/// handlers that hold:
/// - 4 requests start initially;
/// - no 5th request starts at the 1st download completion (`3 + 0.25 + 1 = 4.25 > 4`);
/// - a 5th request starts at the 2nd download completion (`2 + 0.5 + 1 = 3.5 <= 4`),
///   before any attempt ends;
/// - `F3.actor_round_trips` stays at most 1 per page (#3248).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
#[test]
fn all_bodies_download_completion_wakes_actor_before_any_attempt_ends() {
    let env = TestEnv::new();
    let max_body: usize = 4_096;
    let quarter_body = html_of_size(max_body / 4);
    assert_eq!(quarter_body.len(), max_body / 4);
    let budget = (max_body * 4) as u64;

    let mut releasers = Vec::new();
    let mut gates = std::collections::VecDeque::new();
    for _ in 0..6 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        releasers.push(tx);
        gates.push_back(rx);
    }
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify_sent = std::sync::Arc::new(tokio::sync::Notify::new());
    let body_for_site = quarter_body;
    let transport = std::sync::Arc::new(GatedTransport {
        inner: MemorySite::new(move |_| Page::html(body_for_site.clone())),
        sent: std::sync::Arc::clone(&sent),
        gates: std::sync::Arc::new(std::sync::Mutex::new(gates)),
        notify_sent: std::sync::Arc::clone(&notify_sent),
    });

    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let tiers = goodfetch_fetch_tier::FetchTiers::serving(transport);
    let engine = engine_with(tiers).with_metrics(Metrics::new(&provider.meter(METER)));

    let sent_ref = std::sync::Arc::clone(&sent);
    let notify_ref = std::sync::Arc::clone(&notify_sent);
    let (sent_initial, sent_after_first, sent_after_second, handlers_held_at_fifth, report) =
        crawl_on(
            &engine,
            || dependencies(&env, RunStateOptions::default()),
            async move |client| {
                let seeds: Vec<_> = (1..=6)
                    .map(|i| json!({ "url": format!("https://shop.test/p{i}"), "label": "page" }))
                    .collect();
                let started = client
                    .call(
                        "crawl.start",
                        json!({
                            "run_id": "all-bodies-wake",
                            "seeds": seeds,
                            "settings": {
                                "crawl": {
                                    "handler": { "concurrency": 16 },
                                    "analysis": {
                                        "budget_scope": "all_bodies",
                                        "max_pending_bytes": budget,
                                    },
                                },
                                "network": { "max_body_size": max_body },
                                "site_preferences": { "respect_robots_txt": false },
                            },
                            "labels": { "page": {} },
                        }),
                        &mut |_| Reply::Silent,
                    )
                    .await;
                assert!(started["result"].is_object(), "{started}");

                // Wait for the 4 initial downloads to be in flight.
                while sent_ref.lock().unwrap().len() < 4 {
                    notify_ref.notified().await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let sent_initial = sent_ref.lock().unwrap().len();

                // 1st download completes (0.25 * max_body): 3 + 0.25 + 1 = 4.25 > 4.
                let mut releasers = releasers.into_iter();
                releasers.next().unwrap().send(()).unwrap();
                while client.handled.is_empty() {
                    let msg = client.next().await.expect("engine closed early");
                    let _ = client
                        .dispatch_engine_message(msg, &mut |_| Reply::Silent)
                        .await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let sent_after_first = sent_ref.lock().unwrap().len();

                // 2nd download completes (0.25 * max_body): 2 + 0.5 + 1 = 3.5 <= 4.
                // A 5th request must start BEFORE either held handler answers!
                releasers.next().unwrap().send(()).unwrap();
                while client.handled.len() < 2 {
                    let msg = client.next().await.expect("engine closed early");
                    let _ = client
                        .dispatch_engine_message(msg, &mut |_| Reply::Silent)
                        .await;
                }
                while sent_ref.lock().unwrap().len() < 5 {
                    notify_ref.notified().await;
                }
                let sent_after_second = sent_ref.lock().unwrap().len();
                let handlers_held_at_fifth = client.silent.len();

                // Release all remaining downloads and held handlers.
                for tx in releasers {
                    let _ = tx.send(());
                }
                for id in std::mem::take(&mut client.silent) {
                    client
                        .send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                        .await;
                }
                let report = client
                    .call(
                        "run.finish",
                        json!({ "run_id": "all-bodies-wake" }),
                        &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                    )
                    .await;
                (
                    sent_initial,
                    sent_after_first,
                    sent_after_second,
                    handlers_held_at_fifth,
                    report,
                )
            },
        )
        .0;

    assert_eq!(sent_initial, 4, "4 initial downloads start");
    assert_eq!(
        sent_after_first, 4,
        "no 5th request may start at 1st completion (3 + 0.25 + 1 = 4.25 > 4)"
    );
    assert_eq!(
        sent_after_second, 5,
        "5th request must start at 2nd completion (2 + 0.5 + 1 = 3.5 <= 4)"
    );
    assert_eq!(
        handlers_held_at_fifth, 2,
        "5th request must start before any attempt ends"
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0)
    );
    let peak = value_of(
        &registry,
        "goodfetch_crawl_analysis_pending_bytes_peak_bytes",
    )
    .expect("peak gauge recorded");
    assert!(
        peak <= budget as f64,
        "peak must never exceed budget ({budget}), got {peak}"
    );
    let trips = counted(&registry, "frontier_admission", "actor_round_trips").unwrap_or(0.0);
    assert!(
        trips <= 6.0,
        "F3.actor_round_trips must be at most 1 per page (<= 6 for 6 pages), got {trips}"
    );
}

/// Transport for `#3249` hedging tests: fast warm-up paths answer after 10 ms,
/// `/slow` holds its 1st copy for 500 ms and answers any 2nd copy in 5 ms, and
/// `/slow-cancel-hedge` holds its 1st copy for 25 ms and any 2nd copy for 500 ms
/// (so the 2nd copy is cancelled when the 1st wins).
struct HedgeTransport {
    inner: MemorySite,
    counts: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, usize>>>,
}

impl goodfetch_fetch_tier::Transport for HedgeTransport {
    fn send<'a>(
        &'a self,
        hop: &'a goodfetch_fetch_tier::Hop,
        reuse: goodfetch_fetch_tier::Reuse,
    ) -> goodfetch_fetch_tier::Sending<'a, goodfetch_fetch_tier::Sent> {
        let path = hop.url.path().to_owned();
        if path == "/robots.txt" {
            return self.inner.send(hop, reuse);
        }
        let nth = {
            let mut counts = self.counts.lock().unwrap();
            let entry = counts.entry(path.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        let delay = if path == "/slow" {
            if nth == 1 {
                std::time::Duration::from_millis(500)
            } else {
                std::time::Duration::from_millis(5)
            }
        } else if path == "/slow-cancel-hedge" {
            if nth == 1 {
                std::time::Duration::from_millis(25)
            } else {
                std::time::Duration::from_millis(500)
            }
        } else {
            std::time::Duration::from_millis(10)
        };
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            self.inner.send(hop, reuse).await
        })
    }
}

fn run_hedge_under_budget(budget: u64, max_body: usize) -> (usize, usize, f64, f64) {
    let env = TestEnv::new();
    let body = html_of_size(1_024);
    let counts = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let transport = std::sync::Arc::new(HedgeTransport {
        inner: MemorySite::new(move |_| Page::html(body.clone())),
        counts: std::sync::Arc::clone(&counts),
    });
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::serving(transport))
        .with_metrics(Metrics::new(&provider.meter(METER)));

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 20 fast warm-up pages so the route's latency tracker reaches its
            // 20-sample threshold (~10 ms) before `/slow` is fetched.
            let warm: Vec<_> = (0..20)
                .map(|i| json!({ "url": format!("https://shop.test/fast/{i}"), "label": "page" }))
                .collect();
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-hedge",
                        "seeds": warm,
                        "settings": {
                            "crawl": {
                                "keep_alive": true,
                                "handler": { "concurrency": 1 },
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": budget,
                                },
                            },
                            "fetch": {
                                "hedge": { "enabled": true, "max_percent": 100 },
                            },
                            "network": { "max_body_size": max_body },
                            "politeness": { "domain": { "concurrency": 8, "delay": 0 } },
                            "site_preferences": { "respect_robots_txt": false },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            while client.handled.len() < 20 {
                let msg = client.next().await.expect("engine closed early");
                let _ = client
                    .dispatch_engine_message(msg, &mut |_| {
                        Reply::Records(vec![json!({ "ok": true })])
                    })
                    .await;
            }
            for path in ["/slow", "/slow-cancel-hedge"] {
                let added = client
                    .call(
                        "run.add_seed",
                        json!({
                            "run_id": "all-bodies-hedge",
                            "seed": { "url": format!("https://shop.test{path}"), "label": "page" },
                        }),
                        &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                    )
                    .await;
                assert!(added["result"].is_object(), "{added}");
            }
            while client.handled.len() < 22 {
                let msg = client.next().await.expect("engine closed early");
                let _ = client
                    .dispatch_engine_message(msg, &mut |_| {
                        Reply::Records(vec![json!({ "ok": true })])
                    })
                    .await;
            }
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "all-bodies-hedge" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await
        },
    )
    .0;
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");

    let counts = counts.lock().unwrap();
    let slow_sends = *counts.get("/slow").unwrap_or(&0);
    let cancel_sends = *counts.get("/slow-cancel-hedge").unwrap_or(&0);
    let current =
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes").unwrap_or(-1.0);
    let peak = value_of(
        &registry,
        "goodfetch_crawl_analysis_pending_bytes_peak_bytes",
    )
    .unwrap_or(-1.0);
    (slow_sends, cancel_sends, current, peak)
}

/// With `fetch.hedge.enabled` on and a 1st copy slower than its threshold:
/// - at budget 1.5 × `network.max_body_size`, no 2nd copy is sent and pending
///   bytes never exceed budget;
/// - at budget 2 × `network.max_body_size`, a 2nd copy IS sent, and both a
///   winning 2nd copy and a cancelled 2nd copy return pending bytes to 0 (#3249).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:fetch.hedge.enabled`, `operation:crawl.start`
#[test]
fn all_bodies_hedge_second_copy_respects_budget_room_and_returns_on_cancel() {
    let max_body: usize = 4_096;

    // 1.5 × max_body_size: 1st copy takes 1.0x, only 0.5x left -> NO hedge sent.
    let budget_1_5x = (max_body as u64) + (max_body as u64 / 2);
    let (slow_1_5, cancel_1_5, current_1_5, peak_1_5) =
        run_hedge_under_budget(budget_1_5x, max_body);
    assert_eq!(
        slow_1_5, 1,
        "at 1.5x budget no second copy may be sent for /slow"
    );
    assert_eq!(
        cancel_1_5, 1,
        "at 1.5x budget no second copy may be sent for /slow-cancel-hedge"
    );
    assert_eq!(current_1_5, 0.0);
    assert!(
        peak_1_5 <= budget_1_5x as f64,
        "peak exceeded 1.5x budget: {peak_1_5} > {budget_1_5x}"
    );

    // 2 × max_body_size: 1st copy takes 1.0x, 1.0x left -> hedge IS sent.
    let budget_2x = (max_body as u64) * 2;
    let (slow_2, cancel_2, current_2, peak_2) = run_hedge_under_budget(budget_2x, max_body);
    assert_eq!(
        slow_2, 2,
        "at 2x budget a second copy must be sent for /slow"
    );
    assert_eq!(
        cancel_2, 2,
        "at 2x budget a second copy must be sent (and then cancelled) for /slow-cancel-hedge"
    );
    assert_eq!(
        current_2, 0.0,
        "cancelled second copy must return bytes to 0"
    );
    assert!(
        peak_2 <= budget_2x as f64,
        "peak exceeded 2x budget: {peak_2} > {budget_2x}"
    );
}

/// Transport returning a cut mid-body error (`/cut`), an oversized body refused
/// by `network.max_body_size` (`/oversized`), a 403 refusal (`/refused`), and a
/// connection failure (`/failed`), plus a normal page (`/ok`) (#3249).
struct FailingTransport {
    inner: MemorySite,
}

impl goodfetch_fetch_tier::Transport for FailingTransport {
    fn send<'a>(
        &'a self,
        hop: &'a goodfetch_fetch_tier::Hop,
        reuse: goodfetch_fetch_tier::Reuse,
    ) -> goodfetch_fetch_tier::Sending<'a, goodfetch_fetch_tier::Sent> {
        let path = hop.url.path().to_owned();
        if path == "/cut" {
            return Box::pin(async move {
                Err(goodfetch_fetch_tier::TransportFailure::ConnectionReset)
            });
        }
        if path == "/failed" {
            return Box::pin(async move {
                Err(goodfetch_fetch_tier::TransportFailure::ConnectionRefused)
            });
        }
        self.inner.send(hop, reuse)
    }
}

/// Under `all_bodies`, a cut download, a body refused by `network.max_body_size`,
/// a 403/500 refusal, a failed connection, and a sampled Label all stay within
/// the budget and return pending bytes to 0 (#3249).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
#[test]
fn all_bodies_cut_refused_failed_and_sampled_return_pending_bytes_to_zero() {
    let env = TestEnv::new();
    let max_body: usize = 4_096;
    let budget = (max_body * 2) as u64;
    let ok_body = html_of_size(1_024);
    let oversized_body = html_of_size(max_body + 512);
    let transport = std::sync::Arc::new(FailingTransport {
        inner: MemorySite::new(move |url| match url.path() {
            "/oversized" => Page::html(oversized_body.clone()),
            "/refused" => Page::html("denied").with_status(403),
            _ => Page::html(ok_body.clone()),
        }),
    });

    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::serving(transport))
        .with_metrics(Metrics::new(&provider.meter(METER)));

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-ends",
                        "seeds": [
                            { "url": "https://shop.test/cut", "label": "page" },
                            { "url": "https://shop.test/oversized", "label": "page" },
                            { "url": "https://shop.test/refused", "label": "page" },
                            { "url": "https://shop.test/failed", "label": "page" },
                            { "url": "https://shop.test/ok", "label": "sampled" },
                        ],
                        "settings": {
                            "crawl": {
                                "retry": { "max": 0 },
                                "handler": { "concurrency": 8 },
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": budget,
                                },
                            },
                            "fetch": { "tier": "http" },
                            "network": { "max_body_size": max_body },
                            "site_preferences": { "respect_robots_txt": false },
                        },
                        "labels": {
                            "page": {},
                            "sampled": { "settings": { "fetch": { "tier": "auto" } } },
                        },
                    }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "all-bodies-ends" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await
        },
    )
    .0;

    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0),
        "cut, refused, failed, and sampled attempts must return pending bytes to 0"
    );
    let peak = value_of(
        &registry,
        "goodfetch_crawl_analysis_pending_bytes_peak_bytes",
    )
    .expect("peak gauge recorded");
    assert!(
        peak <= budget as f64,
        "peak must never exceed budget ({budget}), got {peak}"
    );
}

/// Regression proof for F1(a): under `all_bodies` with `fetch.tier_race: true`
/// and `max_body_size <= budget < 2 * max_body_size`, the crawl downgrades
/// racing to single-body plans and completes all seeds without deadlocking.
#[test]
fn all_bodies_with_tier_race_and_single_body_budget_downgrades_without_deadlock() {
    let env = TestEnv::new();
    let max_body: usize = 4_096;
    let budget: u64 = 6_144; // >= max_body, < 2 * max_body
    let body = html_of_size(1_024);
    let body_for_site = body.clone();
    let (engine, registry, _provider) = metered_site(move |_| Page::html(body_for_site.clone()));

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "all-bodies-race-downgrade",
                        "seeds": [
                            { "url": "https://shop.test/r1", "label": "page" },
                            { "url": "https://shop.test/r2", "label": "page" },
                            { "url": "https://shop.test/r3", "label": "page" },
                        ],
                        "settings": {
                            "crawl": {
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": budget,
                                },
                            },
                            "fetch": { "tier": "auto", "tier_race": true },
                            "network": { "max_body_size": max_body },
                            "site_preferences": { "respect_robots_txt": false },
                        },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "all-bodies-race-downgrade" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await
        },
    )
    .0;

    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        value_of(&registry, "goodfetch_crawl_analysis_pending_bytes_bytes"),
        Some(0.0)
    );
    let peak = value_of(
        &registry,
        "goodfetch_crawl_analysis_pending_bytes_peak_bytes",
    )
    .expect("peak recorded");
    assert!(peak <= budget as f64, "peak {peak} exceeded {budget}");
}

/// Regression proof for F6: starting a second crawl Run on the same engine
/// must not reset or overwrite an earlier Run's higher
/// `goodfetch.crawl.analysis_pending_bytes_peak`.
#[test]
fn second_crawl_run_preserves_first_runs_analysis_pending_bytes_peak() {
    let env = TestEnv::new();
    let big = html_of_size(8_192);
    let small = html_of_size(512);
    let big_len = big.len() as f64;
    let (engine, registry, _provider) = metered_site(move |url| {
        if url.path() == "/big" {
            Page::html(big.clone())
        } else {
            Page::html(small.clone())
        }
    });

    let (r1, r2) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let s1 = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "peak-run-1",
                        "seeds": [{ "url": "https://shop.test/big", "label": "page" }],
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            assert!(s1["result"].is_object(), "{s1}");
            let r1 = client
                .call("run.finish", json!({ "run_id": "peak-run-1" }), &mut |_| {
                    Reply::Records(vec![json!({ "ok": true })])
                })
                .await;

            let s2 = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "peak-run-2",
                        "seeds": [{ "url": "https://shop.test/small", "label": "page" }],
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            assert!(s2["result"].is_object(), "{s2}");
            let r2 = client
                .call("run.finish", json!({ "run_id": "peak-run-2" }), &mut |_| {
                    Reply::Records(vec![json!({ "ok": true })])
                })
                .await;
            (r1, r2)
        },
    )
    .0;

    assert_eq!(r1["result"]["lifecycle"], json!("finished"), "{r1}");
    assert_eq!(r2["result"]["lifecycle"], json!("finished"), "{r2}");
    assert_eq!(
        value_of(
            &registry,
            "goodfetch_crawl_analysis_pending_bytes_peak_bytes"
        ),
        Some(big_len),
        "starting a second Run must never reset or regress the engine-wide peak gauge"
    );
}

/// Regression proof for F9: `run.resume` refuses invalid `all_bodies` settings
/// overrides with `setting_invalid` naming the offending settings.
#[test]
fn run_resume_refuses_invalid_all_bodies_settings_override() {
    let env = TestEnv::new();
    let body = html_of_size(512);
    let (engine, _registry, _provider) = metered_site(move |_| Page::html(body.clone()));

    let (stopped, refused_unset, refused_small) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "resume-invalid-ab",
                        "seeds": [
                            { "url": "https://shop.test/a", "label": "page" },
                            { "url": "https://shop.test/b", "label": "page" },
                        ],
                        "settings": { "crawl": { "keep_alive": true } },
                        "labels": { "page": {} },
                    }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            let stopped = client
                .call(
                    "run.stop",
                    json!({ "run_id": "resume-invalid-ab" }),
                    &mut |_| Reply::Records(vec![json!({ "ok": true })]),
                )
                .await;
            let refused_unset = client
                .call(
                    "run.resume",
                    json!({
                        "run_id": "resume-invalid-ab",
                        "settings": {
                            "crawl": {
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": null,
                                }
                            }
                        }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let refused_small = client
                .call(
                    "run.resume",
                    json!({
                        "run_id": "resume-invalid-ab",
                        "settings": {
                            "crawl": {
                                "analysis": {
                                    "budget_scope": "all_bodies",
                                    "max_pending_bytes": 1024,
                                }
                            },
                            "network": { "max_body_size": 2048 },
                        }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (stopped, refused_unset, refused_small)
        },
    )
    .0;

    assert_eq!(
        stopped["result"]["lifecycle"],
        json!("stopped"),
        "{stopped}"
    );
    assert_eq!(
        refused_unset["error"]["data"]["code"],
        json!("setting_invalid"),
        "{refused_unset}"
    );
    assert_eq!(
        refused_small["error"]["data"]["code"],
        json!("setting_invalid"),
        "{refused_small}"
    );
}
