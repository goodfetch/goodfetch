//! An attempt that panics (issue 2285, ADR 0148): it ends as a failed
//! attempt with `engine_panicked`, `ended: attempt`, through the same end
//! as every other attempt, so its place on its Connection, its Session's
//! use, its domain's turn and its Lease are given back; it is retried as
//! `crawl.retry.engine_panicked` says, and its domain does not back off.
//! The panic comes from the test's site, inside the attempt's fetch.

use std::time::Duration;

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::{
    PANICS, Reply, crawl, crawl_on, dependencies, engine_with, page_of, run_file, tiers, work_items,
};

/// A crawl of one domain, one work item at a time, whose second seed's
/// attempts panic: the third seed's request still goes, at once after the
/// first's, since the panic neither kept the Connection's one place, the
/// domain's turn nor its Lease, nor backed the domain off. The panicking
/// work item is tried again up to `crawl.retry.max` (2 in the tests'
/// policy) with `crawl.retry.engine_panicked` on, its default, and ends
/// `failed` at once with it off; the Run finishes with nothing leased.
/// Each panicked attempt settled its Session, so the third seed's request
/// is drawn in the one Session the first opened, which has room again
/// (#2178): no draw opened another.
///
/// Covers: `story:3-41`, `setting:crawl.retry.engine_panicked`, `error:engine_panicked`
#[rstest]
#[case::retried_by_default(json!({}), 3)]
#[case::not_retried_when_switched_off(json!({ "retry": { "engine_panicked": false } }), 1)]
fn an_attempt_that_panics_ends_failed_and_gives_back_what_it_held(
    #[case] retry: Value,
    #[case] attempts: i64,
) {
    let env = TestEnv::new();
    let mut crawl_settings = json!({ "handler": { "concurrency": 1 } });
    crawl_settings
        .as_object_mut()
        .unwrap()
        .extend(retry.as_object().unwrap().clone());

    let (report, sent) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "panics",
                        "seeds": [
                            { "url": "https://shop.test/page/1", "label": "page" },
                            { "url": format!("https://shop.test{PANICS}"), "label": "page" },
                            { "url": "https://shop.test/page/2", "label": "page" },
                        ],
                        "settings": { "crawl": crawl_settings },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler =
                |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
            let report = client
                .call("run.finish", json!({ "run_id": "panics" }), &mut handler)
                .await;
            let sent: Vec<(String, tokio::time::Instant, Value)> = client
                .arrivals
                .iter()
                .filter(|(message, _)| message["method"] == "crawl_request.handle")
                .map(|(message, at)| {
                    (
                        page_of(&message["params"]),
                        *at,
                        message["params"]["session"]["id"].clone(),
                    )
                })
                .collect();
            (report, sent)
        },
    );

    let file = run_file(&env, "panics");
    let items: Vec<(String, i64, Option<String>)> = work_items(&file)
        .into_iter()
        .map(|(_, status, attempts, code)| (status, attempts, code))
        .collect();
    let details: Option<String> = file
        .query_row(
            "SELECT details FROM attempt_errors ORDER BY attempt DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let urls: Vec<&str> = sent.iter().map(|(url, ..)| url.as_str()).collect();
    let sessions: Vec<&Value> = sent.iter().map(|(.., session)| session).collect();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["requests"]["succeeded"],
            &report["result"]["requests"]["failed"],
            items,
            details.map(|details| serde_json::from_str::<Value>(&details).unwrap()),
            urls,
            sessions,
            sent[1].1 - sent[0].1,
        ),
        (
            &json!("finished"),
            &json!(2),
            &json!(1),
            vec![
                ("succeeded".to_owned(), 1, None),
                (
                    "failed".to_owned(),
                    attempts,
                    Some("engine_panicked".to_owned())
                ),
                ("succeeded".to_owned(), 1, None),
            ],
            Some(json!({ "ended": "attempt" })),
            vec!["https://shop.test/page/1", "https://shop.test/page/2"],
            vec![&json!("session-1"); 2],
            Duration::ZERO,
        ),
        "{report}"
    );
}

/// Stopping a Run abruptly (`run.abort`) while a page is served must leave
/// zero entries in [`goodfetch_fetch_tier::FetchTiers`]'s tables (#2288).
#[test]
fn a_run_stopped_while_a_page_is_served_leaves_no_table_entry() {
    let env = TestEnv::new();
    let fetch_tiers = tiers();
    let engine = engine_with(fetch_tiers.clone());

    let (during, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "abort-served",
                        "seeds": [{ "url": "https://shop.test/page/1", "label": "page" }],
                        "settings": { "crawl": { "handler": { "concurrency": 1 } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            // Wait until the handler request arrives so the served page is live.
            while client.handled.is_empty() {
                let message = client
                    .next()
                    .await
                    .expect("engine closed before delivering handler request");
                let _ = client
                    .dispatch_engine_message(message, &mut |_| Reply::Silent)
                    .await;
            }
            let during = fetch_tiers.table_counts();
            let report = client
                .call(
                    "run.abort",
                    json!({ "run_id": "abort-served" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (during, report)
        },
    )
    .0;

    assert_eq!(
        during.open, 1,
        "page must be served before abort: {during:?}"
    );
    assert_eq!(
        during.handed, 1,
        "attempt must be live before abort: {during:?}"
    );
    assert_eq!(
        during.by_attempt, 1,
        "attempt ownership must be live before abort: {during:?}"
    );
    assert_eq!(report["result"]["lifecycle"], json!("stopped"), "{report}");
    assert_eq!(
        report["result"]["stop_reason"]["kind"],
        json!("abort"),
        "{report}"
    );
    let after = fetch_tiers.table_counts();
    assert!(
        after.is_empty(),
        "stopping a Run while a page is served must leave zero table entries, got {after:?}"
    );
}

/// An attempt that panics while a served page is live (`pages.open >= 1`)
/// leaves zero entries in [`goodfetch_fetch_tier::FetchTiers`]'s tables
/// (#2288).
#[test]
fn an_attempt_that_panics_leaves_no_table_entry() {
    use std::sync::{Arc, OnceLock};

    use goodfetch_fetch_tier::{FetchTiers, TableCounts};
    use goodfetch_memory_site::{MemorySite, Page};

    const SERVED_PAGE: &str = "/served-then-panics";
    const PANIC_LICENSE: &str = "/panics-license.xml";

    let env = TestEnv::new();
    let tiers_slot: Arc<OnceLock<FetchTiers>> = Arc::new(OnceLock::new());
    let during_slot: Arc<OnceLock<TableCounts>> = Arc::new(OnceLock::new());
    let tiers_for_site = Arc::clone(&tiers_slot);
    let during_for_site = Arc::clone(&during_slot);
    let fetch_tiers = MemorySite::new(move |url| match url.path() {
        SERVED_PAGE => Page::html(
            "<!doctype html><html><head><title>Page</title></head><body><h1>Page</h1></body></html>",
        )
        .with_header(
            "link",
            r#"<https://shop.test/panics-license.xml>; rel="license"; type="application/rsl+xml""#,
        ),
        PANIC_LICENSE => {
            let counts = tiers_for_site
                .get()
                .expect("tiers slot initialized before crawl")
                .table_counts();
            let _ = during_for_site.set(counts);
            panic!("the test's site panics during RSL check while served page is live");
        }
        _ => Page::html("<!doctype html><html><body></body></html>"),
    })
    .tiers();
    assert!(tiers_slot.set(fetch_tiers.clone()).is_ok());
    let engine = engine_with(fetch_tiers.clone());

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "panic-table",
                        "seeds": [{ "url": format!("https://shop.test{SERVED_PAGE}"), "label": "page" }],
                        "settings": {
                            "crawl": {
                                "handler": { "concurrency": 1 },
                                "retry": { "engine_panicked": false },
                            },
                            "site_preferences": {
                                "respect_use_signals": true,
                                "purpose": "collect",
                            },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "panic-table" }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    )
    .0;

    let during = during_slot
        .get()
        .copied()
        .expect("panic must happen during RSL license fetch while served page is live");
    assert!(
        during.open >= 1,
        "served page must be live in pages.open when attempt panics, got {during:?}"
    );
    assert_eq!(
        during.handed, 1,
        "attempt hand-over must be live when attempt panics, got {during:?}"
    );
    assert_eq!(
        during.by_attempt, 1,
        "attempt ownership must be live when attempt panics, got {during:?}"
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(report["result"]["requests"]["failed"], json!(1), "{report}");
    let after = fetch_tiers.table_counts();
    assert!(
        after.is_empty(),
        "a panicking attempt must leave zero table entries, got {after:?}"
    );
}
