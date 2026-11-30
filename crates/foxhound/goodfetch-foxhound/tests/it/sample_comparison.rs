//! Sample comparison cases (spec #579's Testing Decisions; ADRs 0020,
//! 0023, 0103 and 0118), on Foxhound's executable against the Proving
//! ground and Chrome for Testing: under `fetch.tier: auto`, a sample is
//! judged on what each of its runs staged, its Records and its enqueues;
//! the browser's run commits whether or not they match; a listing whose
//! links only its script adds stays on the browser, as does a page a
//! script redirects; Records that differ only in whitespace match;
//! and `fetch.sample.count` below 3 is a weakened control.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::fetch_tiers::{engine, on_auto_from_the_browser, settings, tiers};
use crate::frontier::{Inside, crawl_declaring};

/// The Proving ground's seed.
const SEED: u64 = 768;

const HOST: &str = "tiers.test";

/// Seeds on [`HOST`], each path with its Label.
fn seeds(proving_ground: &ProvingGround, seeds: &[(&str, &str)]) -> Vec<Value> {
    seeds
        .iter()
        .map(|(path, label)| json!({ "url": proving_ground.url(HOST, path), "label": label }))
        .collect()
}

/// Each `fetch_tier` Provenance entry of `run_id` of a Label in `labels`,
/// as `<label> <tier> <chosen>`.
fn chosen(env: &TestEnv, run_id: &str, labels: &[&str]) -> Vec<String> {
    tiers(env, run_id)
        .iter()
        .filter(|entry| labels.iter().any(|label| entry[0] == *label))
        .map(|entry| {
            format!(
                "{} {} {}",
                entry[0].as_str().unwrap(),
                entry[1].as_str().unwrap(),
                entry[2].as_str().unwrap()
            )
        })
        .collect()
}

/// The Records the Run `run_id` committed, in order.
#[expect(
    clippy::disallowed_methods,
    reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
)]
fn committed(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let connection = Connection::open(HomeLayout::of(env.home()).run_file(run_id)).unwrap();
    let mut statement = connection
        .prepare("SELECT data FROM records ORDER BY rowid")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str(&data.unwrap()).unwrap())
        .collect()
}

/// The path of `url`.
fn path_of(url: &str) -> String {
    format!("/{}", url.splitn(4, '/').nth(3).unwrap_or_default())
}

/// `crawl_request.push` of `data` into `pages` from the attempt `handle`.
fn push(inside: &mut Inside<'_>, handle: &Value, data: &Value) {
    let reply = inside.call(
        "crawl_request.push",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": "pages",
            "records": [data],
        }),
    );
    assert!(reply.get("result").is_some(), "{reply}");
}

/// The page's raw HTML, as served or as the DOM stands in the browser.
fn raw_html(inside: &mut Inside<'_>, handle: &Value) -> String {
    let reply = inside.call(
        "page.formats",
        &json!({ "page_id": handle["page_id"], "formats": { "html": { "kind": "raw" } } }),
    );
    reply["result"]["html"]
        .as_str()
        .unwrap_or_else(|| panic!("no HTML: {reply}"))
        .to_owned()
}

/// A listing whose links only its script adds enqueues nothing over HTTP
/// and three links in the browser, so its samples never match and its
/// Label stays on the browser; the pages it links, which stage the same
/// nothing on both tiers, are learned onto `http` (ADR 0103).
///
/// Covers: story:5-114, story:5-116, operation:crawl_request.enqueue, operation:page.formats
#[test]
fn a_listing_whose_links_appear_only_after_script_enqueues_nothing_over_http_and_stays_on_the_browser()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut enqueued: Vec<(String, Value, usize)> = Vec::new();
    let report = crawl_declaring(
        &mut engine,
        "sample-listing",
        &seeds(
            &proving_ground,
            &[
                ("/linked/1", "listing"),
                ("/linked/2", "listing"),
                ("/linked/3", "listing"),
                ("/linked/4", "listing"),
            ],
        ),
        &json!({ "listing": {}, "leaf": {} }),
        &settings(&proving_ground, &on_auto_from_the_browser()),
        &mut |inside, handle| {
            if handle["crawl_request"]["label"] == "listing" {
                let html = raw_html(inside, handle);
                let links: Vec<String> = html
                    .split("href=\"")
                    .skip(1)
                    .filter_map(|link| link.split('"').next())
                    .map(str::to_owned)
                    .collect();
                for link in &links {
                    inside.enqueue(handle, link, "leaf", None);
                }
                enqueued.push((
                    path_of(handle["crawl_request"]["url"].as_str().unwrap()),
                    handle["tier"].clone(),
                    links.len(),
                ));
            }
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());

    let listing: Vec<(&str, Value, usize)> = ["/linked/1", "/linked/2", "/linked/3"]
        .into_iter()
        .flat_map(|path| [(path, json!("http"), 0), (path, json!("browser"), 3)])
        .chain([("/linked/4", json!("browser"), 3)])
        .collect();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            enqueued
                .iter()
                .map(|(path, tier, count)| (path.as_str(), tier.clone(), *count))
                .collect::<Vec<_>>(),
            chosen(&env, "sample-listing", &["listing"]),
            chosen(&env, "sample-listing", &["leaf"])
                .into_iter()
                .filter(|line| line.ends_with("compared"))
                .collect::<Vec<_>>(),
        ),
        (
            &json!("finished"),
            listing,
            [
                "listing browser_fetch sample",
                "listing browser sample",
                "listing browser_fetch sample",
                "listing browser sample",
                "listing browser_fetch sample",
                "listing browser sample",
                "listing browser compared",
            ]
            .map(str::to_owned)
            .to_vec(),
            // Twelve leaves, three links from each listing's browser run;
            // the first three are the samples, the nine after are compared.
            vec!["leaf browser_fetch compared".to_owned(); 9],
        )
    );
}

/// A sample's discarded HTTP run teaches the Frontier nothing (ADR 0020's
/// #768 note): three script-rendered shells that differ only by a query
/// parameter serve one document over HTTP, which would teach that the
/// parameter has no effect and merge the fourth page, still pending, as a
/// `duplicate`. Only the browser's run commits, and it teaches nothing, so
/// the fourth page is crawled in the browser.
///
/// Covers: story:5-114, story:5-116
#[test]
fn a_samples_discarded_http_run_teaches_the_frontier_nothing() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let report = crawl_declaring(
        &mut engine,
        "sample-shells",
        &seeds(
            &proving_ground,
            &[
                ("/blog/1?page=1", "list"),
                ("/blog/1?page=2", "list"),
                ("/blog/1?page=3", "list"),
                ("/blog/1?page=4", "list"),
            ],
        ),
        &json!({ "list": {} }),
        &settings(&proving_ground, &on_auto_from_the_browser()),
        &mut |inside, handle| {
            let items = raw_html(inside, handle)
                .matches("<li class=\"item\">")
                .count();
            push(inside, handle, &json!({ "items": items }));
            json!({ "result": { "records": [] } })
        },
    );
    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "sample-shells" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    let mut outcomes: Vec<(String, Value, Value)> = read["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("{read}"))
        .iter()
        .map(|outcome| {
            (
                path_of(outcome["request"]["url"].as_str().unwrap()),
                outcome["kind"].clone(),
                outcome["reason"].clone(),
            )
        })
        .collect();
    outcomes.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            outcomes,
            chosen(&env, "sample-shells", &["list"]),
        ),
        (
            &json!("finished"),
            (1..=4)
                .map(|page| (
                    format!("/blog/1?page={page}"),
                    json!("succeeded"),
                    Value::Null
                ))
                .collect::<Vec<_>>(),
            [
                "list browser_fetch sample",
                "list browser sample",
                "list browser_fetch sample",
                "list browser sample",
                "list browser_fetch sample",
                "list browser sample",
                "list browser compared",
            ]
            .map(str::to_owned)
            .to_vec(),
        ),
        "{read}"
    );
}

/// A page whose Records differ between the tiers only in whitespace
/// matches, and its Label moves to `http`; one whose Records name their
/// tier never matches and stays on the browser. Either way each sample
/// commits its browser run's Records alone, and a request on `http` its
/// own (ADR 0103).
///
/// Covers: story:5-114, story:5-116, operation:crawl_request.push
#[test]
fn records_that_differ_only_in_whitespace_match_and_the_browsers_run_commits_either_way() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let report = crawl_declaring(
        &mut engine,
        "sample-spaced",
        &seeds(
            &proving_ground,
            &[
                ("/products/1", "spaced"),
                ("/products/2", "spaced"),
                ("/products/3", "spaced"),
                ("/products/4", "spaced"),
                ("/blog/1", "tiered"),
                ("/blog/2", "tiered"),
                ("/blog/3", "tiered"),
            ],
        ),
        &json!({ "spaced": {}, "tiered": {} }),
        &settings(&proving_ground, &on_auto_from_the_browser()),
        &mut |inside, handle| {
            let path = path_of(handle["crawl_request"]["url"].as_str().unwrap());
            let on_http = handle["tier"] == "http";
            let data = if handle["crawl_request"]["label"] == "spaced" {
                let title = if on_http {
                    format!("  {path}\n\t ")
                } else {
                    path.clone()
                };
                json!({ "path": path, "title": title })
            } else {
                json!({ "path": path, "tier": handle["tier"] })
            };
            push(inside, handle, &data);
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());

    let mut records = committed(&env, "sample-spaced");
    records.sort_by_key(|record| record["path"].as_str().unwrap().to_owned());
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            chosen(&env, "sample-spaced", &["spaced", "tiered"])
                .into_iter()
                .filter(|line| line.ends_with("compared"))
                .collect::<Vec<_>>(),
            records,
        ),
        (
            &json!("finished"),
            vec!["spaced browser_fetch compared".to_owned()],
            vec![
                json!({ "path": "/blog/1", "tier": "browser" }),
                json!({ "path": "/blog/2", "tier": "browser" }),
                json!({ "path": "/blog/3", "tier": "browser" }),
                json!({ "path": "/products/1", "title": "/products/1" }),
                json!({ "path": "/products/2", "title": "/products/2" }),
                json!({ "path": "/products/3", "title": "/products/3" }),
                json!({ "path": "/products/4", "title": "  /products/4\n\t " }),
            ],
        )
    );
}

/// A page a script redirects ends its browser run on another URL than its
/// document came from, so its samples never match though they push the
/// same Record, and its Label stays on the browser (ADR 0118).
///
/// Covers: story:5-117, operation:page.wait_for_load_state
#[test]
fn a_script_redirect_keeps_the_label_on_the_browser() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let report = crawl_declaring(
        &mut engine,
        "sample-moving",
        &seeds(
            &proving_ground,
            &[
                ("/moving/1", "moving"),
                ("/moving/2", "moving"),
                ("/moving/3", "moving"),
                ("/moving/4", "moving"),
            ],
        ),
        &json!({ "moving": {} }),
        &settings(&proving_ground, &on_auto_from_the_browser()),
        &mut |inside, handle| {
            let waited = inside.call(
                "page.wait_for_load_state",
                &json!({ "page_id": handle["page_id"], "state": "load" }),
            );
            assert!(waited.get("result").is_some(), "{waited}");
            json!({ "result": { "records": [{ "dataset": "pages", "data": { "moved": true } }] } })
        },
    );
    assert!(engine.finished());

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            chosen(&env, "sample-moving", &["moving"]),
        ),
        (
            &json!("finished"),
            [
                "moving browser_fetch sample",
                "moving browser sample",
                "moving browser_fetch sample",
                "moving browser sample",
                "moving browser_fetch sample",
                "moving browser sample",
                "moving browser compared",
            ]
            .map(str::to_owned)
            .to_vec(),
        )
    );
}

/// `fetch.sample.count` below 3 is a weakened control the Run report's
/// `weakened` names, and a Label takes that many samples: with one, its
/// first matching sample moves it to `http` (ADR 0023).
///
/// Covers: story:5-114, setting:fetch.sample.count
#[test]
fn a_sample_count_below_three_is_a_weakened_control() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let report = crawl_declaring(
        &mut engine,
        "sample-count",
        &seeds(
            &proving_ground,
            &[("/products/1", "page"), ("/products/2", "page")],
        ),
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "auto", "http_from": "browser", "sample": { "count": 1 } } }),
        ),
        &mut |_, _| json!({ "result": { "records": [] } }),
    );
    assert!(engine.finished());

    let weakened: Vec<(Value, Value)> = report["result"]["weakened"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|weakened| weakened["key"] != "egress.private_ranges")
        .map(|weakened| (weakened["key"].clone(), weakened["value"].clone()))
        .collect();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            weakened,
            chosen(&env, "sample-count", &["page"]),
        ),
        (
            &json!("finished"),
            vec![(json!("fetch.sample.count"), json!(1))],
            [
                "page browser_fetch sample",
                "page browser sample",
                "page browser_fetch compared"
            ]
            .map(str::to_owned)
            .to_vec(),
        )
    );
}

/// A choice that served `fetch.sample.refresh_after`'s requests is sampled
/// again: with one request, the Label's next request after the one its
/// choice served is a sample on both tiers again, neither a retry nor a
/// failure, every request succeeding at its first attempt (ADR 0020).
///
/// Covers: story:5-114, setting:fetch.sample.refresh_after
#[test]
fn a_choice_that_served_its_requests_is_sampled_again() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut attempts = Vec::new();
    let report = crawl_declaring(
        &mut engine,
        "sample-refresh",
        &seeds(
            &proving_ground,
            &[
                ("/products/1", "page"),
                ("/products/2", "page"),
                ("/products/3", "page"),
                ("/products/4", "page"),
                ("/products/5", "page"),
            ],
        ),
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": {
                "tier": "auto",
                "http_from": "browser",
                "sample": { "refresh_after": { "requests": 1, "after": 86_400_000 } },
            } }),
        ),
        &mut |_, handle| {
            attempts.push(handle["attempt"].clone());
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            attempts.iter().all(|attempt| *attempt == json!(1)),
            chosen(&env, "sample-refresh", &["page"]),
        ),
        (
            &json!("finished"),
            true,
            [
                "page browser_fetch sample",
                "page browser sample",
                "page browser_fetch sample",
                "page browser sample",
                "page browser_fetch sample",
                "page browser sample",
                "page browser_fetch compared",
                "page browser_fetch sample",
                "page browser sample",
            ]
            .map(str::to_owned)
            .to_vec(),
        )
    );
}

/// With `browser.block_resources: ["image", "font"]` on a crawl's start, no
/// browser run of a sample comparison (under `fetch.tier: auto`, whether
/// HTTP samples come from the transport or `browser_fetch`) nor a forced
/// `browser` run asks for an image or a font (ADR 0117; issue 1636).
///
/// Covers: story:5-114, setting:browser.block_resources
#[rstest::rstest]
#[case::auto_default(json!({ "tier": "auto" }), 6)]
#[case::auto_browser_fetch(json!({ "tier": "auto", "http_from": "browser" }), 6)]
#[case::forced_browser(json!({ "tier": "browser" }), 3)]
fn block_resources_on_a_crawls_start_holds_on_every_browser_run_of_a_sample(
    #[case] fetch: Value,
    #[case] expected_runs: usize,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let report = crawl_declaring(
        &mut engine,
        "sample-blocking",
        &seeds(
            &proving_ground,
            &[
                ("/pictured/1", "page"),
                ("/pictured/2", "page"),
                ("/pictured/3", "page"),
            ],
        ),
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": fetch,
                "browser": { "block_resources": ["image", "font"] },
            }),
        ),
        &mut |_, _| json!({ "result": { "records": [] } }),
    );
    assert!(engine.finished());

    let targets: Vec<String> = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host.split(':').next() == Some(HOST))
        .map(|request| request.target.clone())
        .collect();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            chosen(&env, "sample-blocking", &["page"]).len(),
            targets
                .iter()
                .filter(|target| target.starts_with("/pictured/"))
                .count(),
            targets
                .iter()
                .filter(|target| target.starts_with("/images/") || target.starts_with("/fonts/"))
                .collect::<Vec<_>>(),
        ),
        (
            &json!("finished"),
            expected_runs,
            expected_runs,
            Vec::<&String>::new()
        )
    );
}

/// The `tier_choices` JSON unit stored for `(label, domain_key)` in `run_id`.
fn stored_tier_choice(env: &TestEnv, run_id: &str, label: &str, domain_key: &str) -> Value {
    let connection = Connection::open(HomeLayout::of(env.home()).run_file(run_id)).unwrap();
    let mut statement = connection
        .prepare_cached("SELECT unit FROM tier_choices WHERE label = ?1 AND domain_key = ?2")
        .unwrap();
    let unit: String = statement
        .query_row((label, domain_key), |row| row.get(0))
        .unwrap();
    serde_json::from_str(&unit).unwrap()
}

/// A page whose own content script is blocked by a Filter list (`clean-up.test/needs-script`,
/// EasyList's `/ads.bundle.js$script`) differs between its blocking-on and blocking-off browser
/// samples: the blocking-off browser attempt commits, and the Label learns `blocking_off: true`
/// alongside its tier choice in the run file so subsequent requests load with blocking off on the
/// first try (ADRs 0047 and 0103; issue 1637).
///
/// Covers: story:5-117, setting:fetch.tier
#[test]
fn a_page_that_needs_an_ad_script_keeps_blocking_off_for_its_label() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let clean_up_host = "clean-up.test";
    let clean_up_seeds: Vec<Value> = (1..=4)
        .map(|n| {
            json!({
                "url": proving_ground.url(clean_up_host, &format!("/needs-script?{n}")),
                "label": "article",
            })
        })
        .collect();
    let report = crawl_declaring(
        &mut engine,
        "sample-needs-script",
        &clean_up_seeds,
        &json!({ "article": {} }),
        &settings(&proving_ground, &on_auto_from_the_browser()),
        &mut |inside, handle| {
            let reply = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "text": true } }),
            );
            let text = reply["result"]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("no text: {reply}"));
            push(
                inside,
                handle,
                &json!({
                    "url": handle["crawl_request"]["url"],
                    "text": text,
                }),
            );
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());

    let records = committed(&env, "sample-needs-script");
    let choice = stored_tier_choice(&env, "sample-needs-script", "article", clean_up_host);
    let targets: Vec<String> = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host.split(':').next() == Some(clean_up_host))
        .map(|request| request.target.clone())
        .collect();
    let fourth_fetches = targets
        .iter()
        .filter(|target| target.as_str() == "/needs-script?4")
        .count();
    let script_fetches = targets
        .iter()
        .filter(|target| target.as_str() == "/js/ads.bundle.js")
        .count();

    assert_eq!(report["result"]["lifecycle"], json!("finished"));
    assert_eq!(records.len(), 4, "{records:?}");
    for record in &records {
        assert!(
            record["text"]
                .as_str()
                .is_some_and(|text| text
                    .contains("The article's text, which the site's own script renders.")),
            "every committed Record must come from the blocking-off browser run: {record}"
        );
    }
    assert_eq!(
        (&choice["kind"], &choice["tier"], &choice["blocking_off"]),
        (&json!("learned"), &json!("browser"), &json!(true)),
        "{choice}"
    );
    assert_eq!(
        fourth_fetches, 1,
        "after learning blocking_off, request 4 opens once with blocking off: {targets:?}"
    );
    assert!(
        script_fetches >= 4,
        "each of the 4 committing browser runs loaded /js/ads.bundle.js: {targets:?}"
    );
}

/// A page whose blocked ads/trackers (`clean-up.test/ads`) do not change the
/// extracted results keeps Filter-list blocking on and commits its blocking-on
/// browser attempt during sampling (ADR 0047; issue 1637).
///
/// Covers: story:5-117
#[test]
fn a_page_whose_blocked_ads_do_not_change_results_keeps_blocking_on() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let clean_up_host = "clean-up.test";
    let clean_up_seeds: Vec<Value> = (1..=4)
        .map(|n| {
            json!({
                "url": proving_ground.url(clean_up_host, &format!("/ads?{n}")),
                "label": "article",
            })
        })
        .collect();
    let report = crawl_declaring(
        &mut engine,
        "sample-ads-kept-on",
        &clean_up_seeds,
        &json!({ "article": {} }),
        &settings(&proving_ground, &on_auto_from_the_browser()),
        &mut |inside, handle| {
            let reply = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "text": true } }),
            );
            let text = reply["result"]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("no text: {reply}"));
            push(
                inside,
                handle,
                &json!({
                    "url": handle["crawl_request"]["url"],
                    "text": text,
                }),
            );
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());

    let records = committed(&env, "sample-ads-kept-on");
    let choice = stored_tier_choice(&env, "sample-ads-kept-on", "article", clean_up_host);
    assert_eq!(report["result"]["lifecycle"], json!("finished"));
    assert_eq!(records.len(), 4, "{records:?}");
    assert_eq!(
        (&choice["kind"], &choice["tier"], choice.get("blocking_off")),
        (&json!("learned"), &json!("http"), None),
        "{choice}"
    );
}

/// A handler that declares `expected_records` on `CrawlRequestHandled` keeps
/// its Label's learned tier while the staged Record count matches, and
/// invalidates the choice when it stops matching so the very next request
/// runs as a sample again (ADR 0020; issue 1639).
///
/// Covers: story:5-114, story:5-116
#[test]
fn a_declared_total_mismatch_invalidates_the_learned_tier_and_samples_the_next_request() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let report = crawl_declaring(
        &mut engine,
        "sample-declared-total",
        &seeds(
            &proving_ground,
            &[
                ("/products/1", "page"),
                ("/products/2", "page"),
                ("/products/3", "page"),
                ("/products/4", "page"),
            ],
        ),
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": {
                    "tier": "auto",
                    "http_from": "browser",
                    "sample": { "count": 1 },
                },
            }),
        ),
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            push(inside, handle, &json!({ "url": url }));
            // Request 3 declares a total of 2 while only 1 Record was staged,
            // invalidating the learned tier so request 4 samples again.
            let expected = if url.ends_with("/products/3") { 2 } else { 1 };
            json!({ "result": { "records": [], "expected_records": expected } })
        },
    );
    assert!(engine.finished());

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            chosen(&env, "sample-declared-total", &["page"]),
        ),
        (
            &json!("finished"),
            [
                "page browser_fetch sample",
                "page browser sample",
                "page browser_fetch compared",
                "page browser_fetch compared",
                "page browser_fetch sample",
                "page browser sample",
            ]
            .map(str::to_owned)
            .to_vec(),
        )
    );
}

/// Under a forced `http` tier with default `consent.handling: answer`, a
/// Label's first request on a domain still runs a blocking-off browser wall
/// probe (ADR 0048; issue 1638): on `consent.test/wall` outside
/// `consent.domains`, the wall is recorded for that Label on that domain so
/// that request and every later request answer `blocked` with
/// `consent_required`, without fetching later pages.
///
/// Covers: story:5-118, setting:fetch.tier, block-cause:consent_required
#[test]
fn a_forced_http_tier_still_takes_one_browser_wall_probe_and_blocks_walled_domains_as_consent_required()
 {
    const CONSENT_HOST: &str = "consent.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let first = proving_ground.url(CONSENT_HOST, "/wall");
    let second = proving_ground.url(CONSENT_HOST, "/wall?page=2");
    let mut handled = 0_usize;
    let report = crawl_declaring(
        &mut engine,
        "forced-http-walled",
        &[
            json!({ "url": first, "label": "page" }),
            json!({ "url": second, "label": "page" }),
        ],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |_, _| {
            handled += 1;
            json!({ "result": { "records": [] } })
        },
    );
    let outcomes_reply = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "forced-http-walled" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    let mut outcomes: Vec<(String, Value, Value)> = outcomes_reply["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {outcomes_reply}"))
        .iter()
        .map(|outcome| {
            (
                outcome["request"]["url"].as_str().unwrap().to_owned(),
                outcome["kind"].clone(),
                outcome["cause"].clone(),
            )
        })
        .collect();
    outcomes.sort_by(|left, right| left.0.cmp(&right.0));
    let choice = stored_tier_choice(&env, "forced-http-walled", "page", CONSENT_HOST);
    let wall_requests = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| {
            request.host.split(':').next() == Some(CONSENT_HOST)
                && request.target.starts_with("/wall")
        })
        .count();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            handled,
            outcomes,
            choice,
            wall_requests,
        ),
        (
            &json!("finished"),
            0,
            vec![
                (first, json!("blocked"), json!("consent_required")),
                (second, json!("blocked"), json!("consent_required")),
            ],
            json!({ "kind": "forced", "outcome": { "kind": "walled" } }),
            1,
        )
    );
}

/// When `consent.domains` lists `consent.test`, the forced `http` tier's
/// blocking-off browser wall probe accepts the wall, records `clear`, and
/// serves that request and later requests on the forced `http` tier (ADR
/// 0048; issue 1638).
///
/// Covers: story:5-118, setting:fetch.tier, setting:consent.domains
#[test]
fn a_forced_http_tier_proceeds_when_consent_domains_accepts_the_wall() {
    const CONSENT_HOST: &str = "consent.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&format!("consent.domains = [\"{CONSENT_HOST}\"]\n"));
    let mut engine = engine(&env);

    let first = proving_ground.url(CONSENT_HOST, "/wall");
    let second = proving_ground.url(CONSENT_HOST, "/wall?page=2");
    let mut tiers_seen = Vec::new();
    let report = crawl_declaring(
        &mut engine,
        "forced-http-consent-domain",
        &[
            json!({ "url": first, "label": "page" }),
            json!({ "url": second, "label": "page" }),
        ],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |_, handle| {
            tiers_seen.push(handle["tier"].clone());
            json!({ "result": { "records": [] } })
        },
    );
    assert!(engine.finished());

    let choice = stored_tier_choice(&env, "forced-http-consent-domain", "page", CONSENT_HOST);
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["requests"]["succeeded"],
            tiers_seen,
            chosen(&env, "forced-http-consent-domain", &["page"]),
            choice,
        ),
        (
            &json!("finished"),
            &json!(2),
            vec![json!("http"), json!("http")],
            vec!["page http forced".to_owned(), "page http forced".to_owned()],
            json!({ "kind": "forced", "outcome": { "kind": "clear" } }),
        )
    );
}

/// Under a forced `http` tier with default `consent.handling: answer` and no
/// browser installed in the Browser cache, Foxhound downloads nothing and
/// records `no_wall_test: true` in the Run trace's `fetch_tier` Provenance
/// entry (ADR 0048; issue 1638).
///
/// Covers: story:5-118, setting:fetch.tier
#[test]
fn a_forced_http_tier_without_an_installed_browser_records_no_wall_test_in_provenance() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = crate::attached(&env);

    let report = crawl_declaring(
        &mut engine,
        "forced-http-no-browser",
        &seeds(&proving_ground, &[("/products/1", "page")]),
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |_, _| json!({ "result": { "records": [] } }),
    );
    assert!(engine.finished());

    let entries = crate::fetch_tiers::provenance(&env, "forced-http-no-browser", "fetch_tier");
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            entries.len(),
            entries[0]["tier"].clone(),
            entries[0]["chosen"].clone(),
            entries[0]["no_wall_test"].clone(),
        ),
        (
            &json!("finished"),
            1,
            json!("http"),
            json!("forced"),
            json!(true),
        )
    );
}
