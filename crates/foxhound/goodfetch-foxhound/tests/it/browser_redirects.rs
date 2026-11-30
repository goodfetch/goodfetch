//! Browser tier redirect chains and refresh stubs (spec #579, ticket #1604;
//! ADR 0118): the browser tier follows a crawl request's redirects and refresh
//! stubs as the `http` tier does.
//!
//! - `fetch.redirect.max` stops a redirect loop at `max + 1` requests with
//!   `too_many_redirects` carrying `RedirectLimit::Setting`; a 19-hop chain
//!   reaches its document.
//! - Fetch's 301/302/303/307/308 method and body rules hold across hops.
//! - Unfollowed 3xx (300, no `Location`, non-HTTP(S) `Location`) fail at once
//!   with `response_not_ok`; a status in `crawl.handle_statuses` is delivered
//!   unfollowed.
//! - A 3xx `Retry-After` delays the next hop or fails `response_unavailable`
//!   when past `politeness.retry_after.max`.
//! - Each hop goes through the gate (`out_of_scope`, `duplicate`, `robots_txt`).
//! - Refresh stubs within `fetch.refresh.max_delay` are followed at once from
//!   the document's one read; reloads, `<noscript>`, and longer delays stay.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::BTreeMap;

use goodfetch_test_client::Attached;
use goodfetch_test_support::{ObservedRequest, ProvingGround, ReceivedRequests, TestEnv};
use rstest::rstest;
use serde_json::{Value, json};

use crate::fetch_tiers::{engine, settings};
use crate::frontier::{Inside, crawl_declaring};

const SEED: u64 = 1604;
const HOST: &str = "fetch-edge.test";
const HTTP1_HOST: &str = "http1.test";

fn browser_settings(proving_ground: &ProvingGround, extra: &Value) -> Value {
    let mut more = extra.clone();
    more["fetch"]["tier"] = json!("browser");
    more["politeness"]["domain"]["delay"] = json!(0);
    if more.get("site_preferences").is_none() {
        more["site_preferences"] = json!({ "respect_robots_txt": false });
    }
    settings(proving_ground, &more)
}

fn outcomes_by_path(engine: &mut Attached, run_id: &str) -> BTreeMap<String, Value> {
    let answer = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {answer}"))
        .iter()
        .map(|outcome| {
            let url = outcome["request"]["url"].as_str().unwrap_or_default();
            let path = url::Url::parse(url)
                .map_or_else(|_| url.to_owned(), |parsed| parsed.path().to_owned());
            (path, outcome.clone())
        })
        .collect()
}

fn requests_at(proving_ground: &ProvingGround, host: &str, path: &str) -> Vec<ObservedRequest> {
    let observations = proving_ground.observations().unwrap();
    ReceivedRequests::of(&observations)
        .of_the_case()
        .filter(|request| request.host == host && request.target == path)
        .cloned()
        .collect()
}

fn header_value<'a>(request: &'a ObservedRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(v.as_str()))
}

fn run_browser_crawl(
    proving_ground: &ProvingGround,
    env: &TestEnv,
    run_id: &str,
    seeds: &[Value],
    extra_settings: &Value,
) -> (BTreeMap<String, Value>, BTreeMap<String, (u64, String)>) {
    let mut engine = engine(env);
    let mut handled: BTreeMap<String, (u64, String)> = BTreeMap::new();
    crawl_declaring(
        &mut engine,
        run_id,
        seeds,
        &json!({ "page": {} }),
        &browser_settings(proving_ground, extra_settings),
        &mut |_inside: &mut Inside<'_>, handle: &Value| {
            let req_url = handle["crawl_request"]["url"].as_str().unwrap_or_default();
            let req_path = url::Url::parse(req_url)
                .map(|u| u.path().to_owned())
                .unwrap_or_default();
            let status = handle["response"]["status"].as_u64().unwrap_or(0);
            let final_url = handle["response"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            handled.insert(req_path, (status, final_url));
            json!({ "result": { "records": [] } })
        },
    );
    let outcomes = outcomes_by_path(&mut engine, run_id);
    assert!(engine.finished());
    (outcomes, handled)
}

/// A redirect loop under `fetch.redirect.max` stops at `max + 1` requests with
/// `too_many_redirects` carrying `RedirectLimit::Setting` (ADR 0118).
///
/// Covers: story:5-124, setting:fetch.redirect.max, error:too_many_redirects
#[rstest]
#[case::five(5)]
#[case::nineteen(19)]
fn browser_redirect_loop_stops_at_max_plus_one_requests(#[case] max: u32) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let url = proving_ground.url(HOST, "/redirect/loop");

    let (outcomes, handled) = run_browser_crawl(
        &proving_ground,
        &env,
        &format!("browser-loop-{max}"),
        &[json!({ "url": url, "label": "page" })],
        &json!({ "fetch": { "redirect": { "max": max } } }),
    );

    assert!(handled.is_empty(), "{handled:?}");
    let outcome = &outcomes["/redirect/loop"];
    assert_eq!(outcome["kind"], json!("failed"), "{outcome}");
    assert_eq!(outcome["attempts"], json!(1), "not retryable: {outcome}");
    assert_eq!(
        outcome["error"]["code"],
        json!("too_many_redirects"),
        "{outcome}"
    );
    let details = &outcome["error"]["details"];
    assert_eq!(
        details["hops"].as_array().map(Vec::len),
        Some(max as usize),
        "{details}"
    );
    assert_eq!(
        details["limit"],
        json!({ "kind": "setting", "name": "fetch.redirect.max", "count": max }),
        "{details}"
    );
    assert_eq!(
        requests_at(&proving_ground, HOST, "/redirect/loop").len(),
        max as usize + 1
    );
}

/// A 19-hop chain reaches `/redirect/hops/0`, unfollowed 3xx fail
/// `response_not_ok`, and a status listed in `crawl.handle_statuses` is
/// delivered unfollowed on the browser tier (ADR 0118).
///
/// Covers: story:5-124, setting:fetch.redirect.max, setting:crawl.handle_statuses, error:response_not_ok
#[test]
fn browser_tier_reaches_19_hops_fails_unfollowed_3xx_and_handles_listed_301() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let seeds = vec![
        json!({ "url": proving_ground.url(HOST, "/redirect/hops/19"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/300"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/no-location"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/ftp"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/301/untyped"), "label": "page" }),
    ];

    let (outcomes, handled) = run_browser_crawl(
        &proving_ground,
        &env,
        "browser-3xx-rules",
        &seeds,
        &json!({ "crawl": { "handle_statuses": [301] } }),
    );

    assert_eq!(handled["/redirect/hops/19"].0, 200);
    assert!(
        handled["/redirect/hops/19"].1.ends_with("/redirect/hops/0"),
        "{handled:?}"
    );
    assert_eq!(handled["/redirect/301/untyped"].0, 301);
    assert!(
        handled["/redirect/301/untyped"]
            .1
            .ends_with("/redirect/301/untyped"),
        "{handled:?}"
    );
    assert_eq!(requests_at(&proving_ground, HOST, "/target"), vec![]);

    for path in ["/redirect/300", "/redirect/no-location", "/redirect/ftp"] {
        let outcome = &outcomes[path];
        assert_eq!(outcome["kind"], json!("failed"), "{path}: {outcome}");
        assert_eq!(outcome["attempts"], json!(1), "{path}: {outcome}");
        assert_eq!(
            outcome["error"]["code"],
            json!("response_not_ok"),
            "{path}: {outcome}"
        );
        let status = outcome["error"]["details"]["status"].as_u64().unwrap_or(0);
        assert!((300..400).contains(&status), "{path}: {outcome}");
        assert!(
            outcome["error"]["details"]["fix"]
                .as_str()
                .unwrap_or("")
                .contains("crawl.handle_statuses"),
            "{path}: {outcome}"
        );
    }
}

/// Fetch's 301/302/303/307/308 method and body rules hold across redirect hops
/// on the browser tier (ADR 0118).
///
/// Covers: story:5-124
#[rstest]
#[case::a_301_turns_post_into_get("/redirect/301", "POST", "GET", false)]
#[case::a_302_turns_post_into_get("/redirect/302", "POST", "GET", false)]
#[case::a_303_turns_put_into_get("/redirect/303", "PUT", "GET", false)]
#[case::a_307_keeps_post_and_body("/redirect/307", "POST", "POST", true)]
#[case::a_308_keeps_put_and_body("/redirect/308", "PUT", "PUT", true)]
fn browser_tier_preserves_fetch_redirect_method_and_body_rules(
    #[case] path: &str,
    #[case] method: &str,
    #[case] arrives_as: &str,
    #[case] body_kept: bool,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let seed = json!({
        "url": proving_ground.url(HOST, path),
        "label": "page",
        "method": method,
        "headers": { "content-type": "application/x-www-form-urlencoded" },
        "body": "cT0x",
    });

    let (_, handled) = run_browser_crawl(
        &proving_ground,
        &env,
        "browser-method-rules",
        &[seed],
        &json!({}),
    );

    assert!(handled[path].1.ends_with("/target"), "{handled:?}");
    let target = requests_at(&proving_ground, HOST, "/target");
    assert_eq!(target.len(), 1, "{target:?}");
    assert_eq!(target[0].method, arrives_as, "{:?}", target[0]);
    assert_eq!(
        (
            header_value(&target[0], "content-length").is_some(),
            header_value(&target[0], "content-type").is_some(),
        ),
        (body_kept, body_kept),
        "{:?}",
        target[0]
    );
}

/// Browser redirect hops pass through the gate (`out_of_scope`, `duplicate`,
/// `robots_txt`) and honour 3xx `Retry-After` bounds (ADR 0118).
///
/// Covers: story:5-124, setting:politeness.retry_after.max, error:response_unavailable
#[test]
fn browser_redirect_hops_are_gated_for_scope_duplicate_robots_and_retry_after() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let target_url = proving_ground.url(HOST, "/target");
    let seeds = vec![
        json!({ "url": target_url, "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/302"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/cross-origin"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/redirect/robots"), "label": "page" }),
        json!({ "url": proving_ground.url(HOST, "/retry-after/302/seconds/long"), "label": "page" }),
    ];

    let (outcomes, handled) = run_browser_crawl(
        &proving_ground,
        &env,
        "browser-gated-hops",
        &seeds,
        &json!({
            "crawl": { "scope": { "strategy": "same_hostname" } },
            "site_preferences": { "respect_robots_txt": true },
            "politeness": { "retry_after": { "max": 3_000 } }
        }),
    );

    assert_eq!(handled.len(), 1, "{handled:?}");
    assert!(handled.contains_key("/target"), "{handled:?}");

    assert_eq!(outcomes["/redirect/302"]["kind"], json!("skipped"));
    assert_eq!(
        outcomes["/redirect/302"]["reason"],
        json!("duplicate"),
        "{}",
        outcomes["/redirect/302"]
    );
    assert_eq!(outcomes["/redirect/cross-origin"]["kind"], json!("skipped"));
    assert_eq!(
        outcomes["/redirect/cross-origin"]["reason"],
        json!("out_of_scope"),
        "{}",
        outcomes["/redirect/cross-origin"]
    );
    assert_eq!(requests_at(&proving_ground, HTTP1_HOST, "/target"), vec![]);

    assert_eq!(outcomes["/redirect/robots"]["kind"], json!("skipped"));
    assert_eq!(
        outcomes["/redirect/robots"]["reason"],
        json!("robots_txt"),
        "{}",
        outcomes["/redirect/robots"]
    );
    assert_eq!(
        requests_at(&proving_ground, HOST, "/private/target"),
        vec![]
    );

    let long_retry = &outcomes["/retry-after/302/seconds/long"];
    assert_eq!(long_retry["kind"], json!("failed"), "{long_retry}");
    assert_eq!(
        long_retry["error"]["code"],
        json!("response_unavailable"),
        "{long_retry}"
    );
    assert_eq!(
        long_retry["error"]["details"]["status"],
        json!(302),
        "{long_retry}"
    );
    assert!(
        long_retry["error"]["details"]["retry_after"].is_string(),
        "{long_retry}"
    );
}

/// Refresh stubs within `fetch.refresh.max_delay` are followed at once on the
/// browser tier while longer delays, `<noscript>`, and reloads stay (ADR 0118).
///
/// Covers: story:5-125, setting:fetch.refresh.max_delay
#[rstest]
#[case::default_100s(
    json!(100_000),
    &[
        ("/refresh/header", "/target"),
        ("/refresh/meta/0", "/target"),
        ("/refresh/meta/5", "/target"),
        ("/refresh/meta/200", "/refresh/meta/200"),
    ]
)]
#[case::null_any_delay(
    json!(null),
    &[
        ("/refresh/meta/200", "/target"),
        ("/refresh/noscript", "/refresh/noscript"),
        ("/refresh/no-url", "/refresh/no-url"),
        ("/refresh/self", "/refresh/self"),
    ]
)]
#[case::zero_only_instant(
    json!(0),
    &[
        ("/refresh/meta/0", "/target"),
        ("/refresh/meta/5", "/refresh/meta/5"),
    ]
)]
fn browser_tier_follows_refresh_stubs_within_max_delay_at_once(
    #[case] max_delay: Value,
    #[case] cases: &[(&str, &str)],
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    for (index, (path, expected_end)) in cases.iter().enumerate() {
        let seed = json!({ "url": proving_ground.url(HOST, path), "label": "page" });
        let (_, handled) = run_browser_crawl(
            &proving_ground,
            &env,
            &format!("browser-refresh-{index}"),
            &[seed],
            &json!({ "fetch": { "refresh": { "max_delay": max_delay } } }),
        );
        let (status, final_url) = handled
            .get(*path)
            .unwrap_or_else(|| panic!("missing handled entry for {path}: {handled:?}"));
        assert_eq!(*status, 200, "{path}: {handled:?}");
        assert!(
            final_url.ends_with(expected_end),
            "{path} under max_delay={max_delay}: expected end {expected_end}, got {final_url}"
        );
    }
}

/// A `POST` that 302-redirects to `GET /target` records `(GET, /target)` via
/// `HopChecks::reached`, so a subsequent `GET /target` is skipped as
/// `duplicate` (matching the `http` tier, ADR 0118 and ADR 0120).
///
/// Covers: story:5-124
#[test]
fn browser_post_302_records_get_key_so_following_get_is_duplicate() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let post_seed = json!({
        "url": proving_ground.url(HOST, "/redirect/302"),
        "label": "page",
        "method": "POST",
        "headers": { "content-type": "application/x-www-form-urlencoded" },
        "body": "cT0x",
    });
    let get_target = proving_ground.url(HOST, "/target");

    let mut engine = engine(&env);
    let mut handled = Vec::new();
    crawl_declaring(
        &mut engine,
        "browser-post-302-dedup",
        &[post_seed],
        &json!({ "page": {} }),
        &browser_settings(&proving_ground, &json!({})),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let final_url = handle["response"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            handled.push(final_url);
            // Enqueue `GET /target` after the POST->302->GET reached it: the
            // Frontier must already hold `(GET, /target, None)` as visited.
            let enqueued = inside.enqueue(handle, &get_target, "page", None);
            assert_eq!(
                enqueued["kind"],
                json!("not_added"),
                "GET /target must be deduplicated against POST->302->GET reached key: {enqueued}"
            );
            assert_eq!(
                enqueued["reason"],
                json!("duplicate"),
                "GET /target must be deduplicated against POST->302->GET reached key: {enqueued}"
            );
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());
    assert_eq!(handled.len(), 1, "{handled:?}");
    assert!(handled[0].ends_with("/target"), "{handled:?}");
}

/// On the browser tier, a response whose `Content-Type` is refused by
/// `crawl.content_types` ends `skipped` (`content_type`) without following its
/// `Refresh` response header, matching the `http` tier (ADRs 0118 and 0119).
///
/// Covers: story:5-125, setting:crawl.content_types
#[test]
fn browser_refuses_disallowed_content_type_before_following_refresh_header() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let seed = json!({
        "url": proving_ground.url(HOST, "/refresh/header"),
        "label": "page",
    });

    let (outcomes, handled) = run_browser_crawl(
        &proving_ground,
        &env,
        "browser-refresh-refused-type",
        &[seed],
        &json!({ "crawl": { "content_types": ["application/json"] } }),
    );

    assert!(handled.is_empty(), "{handled:?}");
    let outcome = &outcomes["/refresh/header"];
    assert_eq!(outcome["kind"], json!("skipped"), "{outcome}");
    assert_eq!(outcome["reason"], json!("content_type"), "{outcome}");
    assert_eq!(
        requests_at(&proving_ground, HOST, "/target"),
        vec![],
        "Refresh header must not be followed when Content-Type is refused"
    );
}
