//! The light-browser tier (spec #579; ADRs 0020 and 0093), on Foxhound's
//! executable against the Proving ground, Chrome for Testing and
//! Lightpanda, laid out in the test's Browser cache from the tests' copy
//! (`ci/lightpanda-fetch.sh`): where `fetch.light_browser` allows it, a
//! Label whose script-rendered pages match Chrome's on Lightpanda is
//! learned onto `light_browser`, whose requests Lightpanda sends from its
//! own process through the engine's bridge; a Label whose pages need
//! pixels stays on the browser; and a call the tier cannot serve
//! escalates under `auto` and fails with `browser_required` under a
//! forced tier. The tier table cases on this tier (spec #582) take each
//! row's call in turn, forced and under `auto`. Lightpanda's bridge sends
//! past any proxy, so a Run that sets one and allows the tier fails its
//! start, nothing reaching the site (#1640).

use goodfetch_test_client::Attached;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache_with_lightpanda};
use serde_json::{Value, json};

use crate::fetch_tiers::{
    engine_on, order, order_methods, ordering, requests_for, settings, tiers,
};
use crate::frontier::{Inside, crawl_declaring};

/// The Proving ground's seed.
const SEED: u64 = 771;

const HOST: &str = "tiers.test";

/// Seeds on [`HOST`], each path with its Label.
fn seeds(proving_ground: &ProvingGround, seeds: &[(&str, &str)]) -> Vec<Value> {
    seeds
        .iter()
        .map(|(path, label)| json!({ "url": proving_ground.url(HOST, path), "label": label }))
        .collect()
}

/// Each `fetch_tier` Provenance entry of `run_id` of a Label in `labels`,
/// as `<label> <tier> <chosen>`, with the call of an escalation.
fn chosen(env: &TestEnv, run_id: &str, labels: &[&str]) -> Vec<String> {
    tiers(env, run_id)
        .iter()
        .filter(|entry| labels.iter().any(|label| entry[0] == *label))
        .map(|entry| {
            let line = format!(
                "{} {} {}",
                entry[0].as_str().unwrap(),
                entry[1].as_str().unwrap(),
                entry[2].as_str().unwrap()
            );
            match entry[4].as_str() {
                Some(call) if entry[2] == "escalation" => format!("{line} {call}"),
                _ => line,
            }
        })
        .collect()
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

/// The texts of the elements `open` starts in `html`, up to their closing
/// tag.
fn texts(html: &str, open: &str) -> Vec<String> {
    html.split(open)
        .skip(1)
        .filter_map(|rest| rest.split('<').next())
        .map(str::to_owned)
        .collect()
}

/// The path of `url`.
fn path_of(url: &str) -> String {
    format!("/{}", url.splitn(4, '/').nth(3).unwrap_or_default())
}

/// The engine, its Browser cache holding Chrome for Testing and Lightpanda.
fn engine(env: &TestEnv) -> Attached {
    let cache = browser_cache_with_lightpanda(env)
        .expect("Playwright's Chrome for Testing and the tests' Lightpanda are installed");
    engine_on(env, &cache)
}

/// Under `auto`, a Run that allows the light-browser tier and sends its
/// HTTP from the browser (`fetch.http_from: browser`) samples each
/// Label on `http`, which Provenance records as `browser_fetch`, its
/// document sent from the Session's browser (issue 2409), on
/// `light_browser` and on `browser`: a listing its script
/// fills differs over `http` and matches on Lightpanda, so its Label moves
/// to `light_browser`, where its next request is served from the
/// document Lightpanda's run of its script left, Lightpanda sending it
/// from its own process; a page whose text only painted pixels give
/// differs on Lightpanda too, so its Label stays on the browser.
///
/// Covers: `story:5-120`, `story:5-114`, `setting:fetch.light_browser`, `operation:page.formats`
#[test]
fn a_label_whose_sample_matches_chromes_runs_on_lightpanda_and_one_that_differs_stays_on_the_browser()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut handled: Vec<(String, Value, Value)> = Vec::new();
    let report = crawl_declaring(
        &mut engine,
        "light",
        &seeds(
            &proving_ground,
            &[
                ("/blog/1", "listing"),
                ("/blog/2", "listing"),
                ("/blog/3", "listing"),
                ("/blog/4", "listing"),
                ("/painted/1", "painted"),
                ("/painted/2", "painted"),
                ("/painted/3", "painted"),
                ("/painted/4", "painted"),
            ],
        ),
        &json!({ "listing": {}, "painted": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "auto", "light_browser": true, "http_from": "browser" } }),
        ),
        &mut |inside, handle| {
            let html = raw_html(inside, handle);
            let data = if handle["crawl_request"]["label"] == "listing" {
                json!(texts(&html, "<li class=\"item\">"))
            } else {
                json!(texts(&html, "<p class=\"painted\">"))
            };
            handled.push((
                path_of(handle["crawl_request"]["url"].as_str().unwrap()),
                handle["tier"].clone(),
                data.clone(),
            ));
            inside.push(handle, "pages", json!({ "read": data }));
            json!({ "result": {} })
        },
    );
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    let sampled = |label: &str| {
        let mut lines = Vec::new();
        for _ in 0..3 {
            for tier in ["browser_fetch", "light_browser", "browser"] {
                lines.push(format!("{label} {tier} sample"));
            }
        }
        lines
    };
    let lightpanda_sent = observations.to_string().contains("Lightpanda/");
    let fourth: Vec<(String, Value)> = handled
        .iter()
        .filter(|(path, _, _)| path.ends_with("/4"))
        .map(|(path, tier, _)| (path.clone(), tier.clone()))
        .collect();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            chosen(&env, "light", &["listing"]),
            chosen(&env, "light", &["painted"]),
            fourth,
            handled
                .iter()
                .filter(|(path, tier, _)| path == "/painted/1" && tier != "http")
                .map(|(_, tier, data)| (tier.clone(), data.clone()))
                .collect::<Vec<_>>(),
            lightpanda_sent,
        ),
        (
            &json!("finished"),
            [
                sampled("listing"),
                vec!["listing light_browser compared".to_owned()]
            ]
            .concat(),
            [
                sampled("painted"),
                vec!["painted browser compared".to_owned()]
            ]
            .concat(),
            vec![
                ("/blog/4".to_owned(), json!("light_browser")),
                ("/painted/4".to_owned(), json!("browser")),
            ],
            vec![
                (json!("light_browser"), json!(["alpha 0"])),
                (json!("browser"), json!(["alpha 255"])),
            ],
            true,
        ),
        "{observations}"
    );
}

/// A call the light-browser tier cannot serve exactly, `locator.click`, a
/// gesture, escalates its request to the browser under `auto`, where it is
/// served; under a forced `light_browser`, `page.evaluate` is served live
/// without `browser_required` (issue 1653), while `locator.click` fails with
/// `browser_required` naming `fetch.tier` and the call, and nothing
/// escalates (ADR 0093). Under `auto`, its HTTP leaves from the browser
/// (`fetch.http_from: browser`).
///
/// Covers: `story:5-120`, `story:5-115`, `error:browser_required`, `operation:page.evaluate`, `operation:locator.click`
#[test]
fn a_call_the_light_browser_cannot_serve_escalates_under_auto_and_fails_when_forced() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut auto_clicks = Vec::new();
    let learned = crawl_declaring(
        &mut engine,
        "light-auto",
        &seeds(
            &proving_ground,
            &[
                ("/blog/1", "listing"),
                ("/blog/2", "listing"),
                ("/blog/3", "listing"),
                ("/blog/4", "listing"),
            ],
        ),
        &json!({ "listing": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "auto", "light_browser": true, "http_from": "browser" } }),
        ),
        &mut |inside, handle| {
            let html = raw_html(inside, handle);
            if handle["crawl_request"]["url"]
                .as_str()
                .unwrap()
                .ends_with("/blog/4")
            {
                let reply = inside.call(
                    "locator.click",
                    &json!({ "locator": { "page_id": handle["page_id"], "selector": "h1" } }),
                );
                auto_clicks.push((
                    handle["tier"].clone(),
                    reply
                        .get("error")
                        .map_or_else(|| json!("served"), |error| error["data"]["code"].clone()),
                ));
                if reply.get("error").is_some() {
                    return json!({ "error": reply["error"] });
                }
            }
            inside.push(
                handle,
                "pages",
                json!({ "items": texts(&html, "<li class=\"item\">") }),
            );
            json!({ "result": {} })
        },
    );

    let mut forced_calls = Vec::new();
    let forced = crawl_declaring(
        &mut engine,
        "light-forced",
        &seeds(&proving_ground, &[("/blog/5", "listing")]),
        &json!({ "listing": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "light_browser", "light_browser": true } }),
        ),
        &mut |inside, handle| {
            let eval = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": "() => document.querySelectorAll('li.item').length" }),
            );
            let click = inside.call(
                "locator.click",
                &json!({ "locator": { "page_id": handle["page_id"], "selector": "li.item" } }),
            );
            forced_calls.push((
                handle["tier"].clone(),
                eval["result"]["value"].clone(),
                click["error"]["data"]["code"].clone(),
                click["error"]["data"]["call"].clone(),
            ));
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let learned_lines = chosen(&env, "light-auto", &["listing"]);
    assert_eq!(
        (
            &learned["result"]["lifecycle"],
            learned_lines[9..].to_vec(),
            auto_clicks.len(),
            auto_clicks.last().cloned(),
            &forced["result"]["lifecycle"],
            chosen(&env, "light-forced", &["listing"]),
            forced_calls,
        ),
        (
            &json!("finished"),
            vec![
                "listing light_browser compared".to_owned(),
                "listing browser escalation locator.click".to_owned(),
            ],
            2,
            Some((json!("browser"), json!("served"))),
            &json!("finished"),
            vec!["listing light_browser forced".to_owned()],
            vec![(
                json!("light_browser"),
                json!(3),
                json!("browser_required"),
                json!("locator.click")
            )],
        )
    );
}

/// A crawl request `POST /orders` with a body, or a `GET` with that body,
/// on a forced `light_browser` tier: Lightpanda's run loads a URL with a
/// `GET` and no body, so the tier refuses the request before anything is
/// sent, and it ends `failed` with `browser_required` naming the tier and
/// what of the crawl request it cannot send, never as a bodiless `GET`
/// (issue 2471).
///
/// Covers: `story:6-212`, `story:5-120`, `setting:fetch.light_browser`, `error:browser_required`
#[rstest::rstest]
#[case::a_post("POST", "crawl_request.method")]
#[case::a_get_with_a_body("GET", "crawl_request.body")]
fn a_crawl_request_with_a_method_or_body_on_a_forced_light_browser_fails_with_browser_required_and_sends_nothing(
    #[case] method: &str,
    #[case] unsendable: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let mut request = order(&proving_ground);
    request["method"] = json!(method);

    let mut seen = Vec::new();
    crawl_declaring(
        &mut engine,
        "light-post-forced",
        &[request],
        &json!({ "order": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "light_browser", "light_browser": true },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut ordering(&mut seen),
    );
    let answer = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "light-post-forced" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    let ended: Vec<Value> = answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {answer}"))
        .iter()
        .map(|outcome| {
            let details = &outcome["error"]["details"];
            json!([
                outcome["kind"],
                outcome["error"]["code"],
                details["key"],
                details["tier"],
                details["call"]
            ])
        })
        .collect();
    assert_eq!(
        (order_methods(&proving_ground), seen, ended),
        (
            Vec::<String>::new(),
            Vec::new(),
            vec![json!([
                "failed",
                "browser_required",
                "fetch.tier",
                "light_browser",
                unsendable
            ])],
        )
    );
}

/// Under `auto`, a `POST` crawl request with a body on a Label its samples
/// moved onto the light-browser tier escalates to the browser before
/// Lightpanda sends anything: the site receives it only as that `POST`,
/// from Chrome, and Provenance names the crawl request's method as what
/// escalated it (issue 2471). Its HTTP leaves from the browser
/// (`fetch.http_from: browser`).
///
/// Covers: `story:6-212`, `story:6-259`, `story:5-120`, `setting:fetch.light_browser`
#[test]
fn a_post_crawl_request_on_a_label_learned_onto_the_light_browser_escalates_to_the_browser() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let mut sent = seeds(
        &proving_ground,
        &[
            ("/blog/1", "listing"),
            ("/blog/2", "listing"),
            ("/blog/3", "listing"),
        ],
    );
    sent.push(json!({
        "url": proving_ground.url(HOST, "/blog/4"),
        "label": "listing",
        "method": "POST",
        "body": "cmVhZA==",
    }));

    let mut handled = Vec::new();
    crawl_declaring(
        &mut engine,
        "light-post-auto",
        &sent,
        &json!({ "listing": {} }),
        &settings(
            &proving_ground,
            &json!({
                "crawl": { "handle_statuses": [404] },
                "fetch": { "tier": "auto", "light_browser": true, "http_from": "browser" },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |inside, handle| {
            let html = raw_html(inside, handle);
            handled.push((
                path_of(handle["crawl_request"]["url"].as_str().unwrap()),
                handle["tier"].clone(),
            ));
            inside.push(
                handle,
                "pages",
                json!({ "items": texts(&html, "<li class=\"item\">") }),
            );
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let fourth: Vec<(String, bool)> = requests_for(&proving_ground, HOST, "/blog/4")
        .iter()
        .map(|request| {
            (
                request.method.clone(),
                request
                    .header("user-agent")
                    .is_some_and(|agent| agent.contains("Lightpanda/")),
            )
        })
        .collect();
    let lines = chosen(&env, "light-post-auto", &["listing"]);
    assert_eq!(
        (
            fourth,
            handled
                .iter()
                .filter(|(path, _)| path == "/blog/4")
                .cloned()
                .collect::<Vec<_>>(),
            lines[9..].to_vec(),
        ),
        (
            vec![("POST".to_owned(), false)],
            vec![("/blog/4".to_owned(), json!("browser"))],
            vec!["listing browser escalation crawl_request.method".to_owned()],
        )
    );
}

/// The rows of spec #582's served-call table a handler's call reaches on
/// the light-browser tier, in the order of the requests that make them.
/// The question and layout rows (`boundingBox`, `screenshot`) have no call
/// in the catalog yet (#1091), so only the table's own cases hold them.
const ROWS: [&str; 9] = [
    "formats", "rendered", "absent", "response", "script", "click", "goto", "request", "close",
];

/// What a case reads of a call's result.
type Part = fn(&Value) -> Value;

/// The call of the row `row` on the handler's page `page_id`, whose
/// static listing is at `products`: its method, its params and what a
/// case reads of its result. The waits give up after 100 ms, so in the
/// browser, which serves them, they answer `deadline_exceeded`.
fn row_call(row: &str, page_id: &Value, products: &str) -> (&'static str, Value, Part) {
    let locator = |selector: &str| json!({ "page_id": page_id, "selector": selector });
    let served: Part = |_| json!("served");
    match row {
        "formats" => (
            "page.formats",
            json!({ "page_id": page_id, "formats": { "markdown": true } }),
            |result| result["main_content"].clone(),
        ),
        "rendered" => (
            "locator.wait_for_count",
            json!({ "locator": locator("li.item"), "count": { "min": 1 } }),
            |result| result["count"].clone(),
        ),
        "absent" => (
            "locator.wait_for",
            json!({ "locator": locator("#absent"), "state": "attached", "timeout": 100 }),
            served,
        ),
        "response" => (
            "page.wait_for_response",
            json!({
                "page_id": page_id,
                "url": { "kind": "glob", "pattern": "**/never" },
                "timeout": 100,
            }),
            served,
        ),
        "script" => (
            "page.evaluate",
            json!({
                "page_id": page_id,
                "function": "() => document.querySelectorAll('li.item').length",
            }),
            |result| result["value"].clone(),
        ),
        "click" => ("locator.click", json!({ "locator": locator("h1") }), served),
        "goto" => (
            "page.goto",
            json!({ "page_id": page_id, "url": products }),
            |result| result["response"]["status"].clone(),
        ),
        "request" => (
            "page.request",
            json!({ "page_id": page_id, "url": products }),
            |result| result["status"].clone(),
        ),
        _ => ("page.close", json!({ "page_id": page_id }), served),
    }
}

/// What each row's request saw, by row: each tier its handler ran on, with
/// its call's answer.
type ByRow = std::collections::BTreeMap<String, Vec<(Value, Value)>>;

/// A handler that makes, on the page `/blog/<n>` whose `n` is `first` or
/// more, the call of row `n - first` of [`ROWS`], and records its answer
/// in `seen`: a call its tier does not serve ends the run with its error,
/// as an SDK's handler raising it would; any other answer, a served wait's
/// `deadline_exceeded` included, ends it with no Record. Earlier pages,
/// the samples, make no row's call and answer the listing's entries as a
/// Record, which only a tier that ran its script reads.
fn rows_handler(
    first: usize,
    seen: &mut ByRow,
) -> impl FnMut(&mut Inside<'_>, &Value) -> Value + '_ {
    move |inside, handle| {
        let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
        let number: usize = url.rsplit('/').next().unwrap().parse().unwrap();
        let Some(row) = number.checked_sub(first).and_then(|index| ROWS.get(index)) else {
            let items = texts(&raw_html(inside, handle), "<li class=\"item\">");
            inside.push(handle, "pages", json!({ "items": items }));
            return json!({ "result": {} });
        };
        let products = url.replace(&format!("/blog/{number}"), "/products/1");
        let (method, params, part) = row_call(row, &handle["page_id"], &products);
        let reply = inside.call(method, &params);
        let answer = crate::served_calls::read(&reply, part);
        seen.entry((*row).to_owned())
            .or_default()
            .push((handle["tier"].clone(), answer.clone()));
        if answer == "browser_required" || answer == "attempt_ended" {
            json!({ "error": reply["error"] })
        } else {
            json!({ "result": {} })
        }
    }
}

/// Seeds `/blog/<n>` of the Label `listing` for each `n` of `numbers`, with
/// their paths.
fn listing(
    proving_ground: &ProvingGround,
    numbers: std::ops::Range<usize>,
) -> (Vec<Value>, Vec<String>) {
    let paths: Vec<String> = numbers.map(|number| format!("/blog/{number}")).collect();
    let pages: Vec<(&str, &str)> = paths
        .iter()
        .map(|path| (path.as_str(), "listing"))
        .collect();
    (seeds(proving_ground, &pages), paths)
}

/// Tier table cases on a forced light-browser tier: each row's call on a
/// script-rendered page is served exactly where the table says, its
/// content read without layout, and any other fails with
/// `browser_required`, the request ending `failed` in one attempt, nothing
/// escalating.
///
/// Covers: `story:6-261`, `story:6-259`, `story:5-120`, `setting:fetch.light_browser`, `error:browser_required`, `operation:page.formats`, `operation:locator.wait_for_count`, `operation:locator.wait_for`, `operation:page.wait_for_response`, `operation:page.evaluate`, `operation:locator.click`, `operation:page.goto`, `operation:page.request`, `operation:page.close`
#[test]
fn under_a_forced_light_browser_each_row_is_served_as_the_table_says_or_refused() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let first = 11;
    let (seeds, _) = listing(&proving_ground, first..first + ROWS.len());

    let mut seen = ByRow::new();
    crawl_declaring(
        &mut engine,
        "light-table-forced",
        &seeds,
        &json!({ "listing": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "light_browser", "light_browser": true } }),
        ),
        &mut rows_handler(first, &mut seen),
    );
    let mut ended = crate::served_calls::ended(&mut engine, "light-table-forced");
    assert!(engine.finished());

    let light = |answer: Value| vec![(json!("light_browser"), answer)];
    let expected_seen = ByRow::from([
        ("formats".to_owned(), light(json!("found"))),
        ("rendered".to_owned(), light(json!(3))),
        ("absent".to_owned(), light(json!("deadline_exceeded"))),
        ("response".to_owned(), light(json!("deadline_exceeded"))),
        ("script".to_owned(), light(json!(3))),
        ("click".to_owned(), light(json!("browser_required"))),
        ("goto".to_owned(), light(json!(200))),
        ("request".to_owned(), light(json!(200))),
        ("close".to_owned(), light(json!("served"))),
    ]);
    let mut expected_ended = vec![
        json!(["/blog/11", "succeeded", null, 1]),
        json!(["/blog/12", "succeeded", null, 1]),
        json!(["/blog/13", "succeeded", null, 1]),
        json!(["/blog/14", "succeeded", null, 1]),
        json!(["/blog/15", "succeeded", null, 1]),
        json!(["/blog/16", "failed", "browser_required", 1]),
        json!(["/blog/17", "succeeded", null, 1]),
        json!(["/blog/18", "succeeded", null, 1]),
        json!(["/blog/19", "succeeded", null, 1]),
    ];
    ended.sort_by_key(ToString::to_string);
    expected_ended.sort_by_key(ToString::to_string);
    assert_eq!((seen, ended), (expected_seen, expected_ended));
}

/// The same rows under `auto`, on a Label its samples moved onto the
/// light-browser tier: a call the tier serves is answered there, and one
/// it cannot serve exactly ends that run and runs the same handler again
/// in the browser in the same attempt, where it is served; every request
/// ends `succeeded` in one attempt, and Provenance names each call that
/// escalated. Its HTTP leaves from the browser (`fetch.http_from:
/// browser`).
///
/// Covers: `story:6-261`, `story:6-259`, `story:5-120`, `story:5-115`, `setting:fetch.light_browser`, `error:attempt_ended`, `operation:page.formats`, `operation:locator.wait_for_count`, `operation:locator.wait_for`, `operation:page.wait_for_response`, `operation:page.evaluate`, `operation:locator.click`, `operation:page.goto`, `operation:page.request`, `operation:page.close`
#[test]
fn under_auto_a_call_the_light_browser_cannot_serve_escalates_its_request_once() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let first = 4;
    let (seeds, _) = listing(&proving_ground, 1..first + ROWS.len());

    let mut seen = ByRow::new();
    crawl_declaring(
        &mut engine,
        "light-table-auto",
        &seeds,
        &json!({ "listing": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "auto", "light_browser": true, "http_from": "browser" } }),
        ),
        &mut rows_handler(first, &mut seen),
    );
    let ended = crate::served_calls::ended(&mut engine, "light-table-auto");
    assert!(engine.finished());

    let light = |answer: Value| vec![(json!("light_browser"), answer)];
    let escalated = |answer: Value| {
        vec![
            (json!("light_browser"), json!("attempt_ended")),
            (json!("browser"), answer),
        ]
    };
    let expected_seen = ByRow::from([
        ("formats".to_owned(), light(json!("found"))),
        ("rendered".to_owned(), light(json!(3))),
        ("absent".to_owned(), light(json!("deadline_exceeded"))),
        ("response".to_owned(), light(json!("deadline_exceeded"))),
        ("script".to_owned(), light(json!(3))),
        ("click".to_owned(), escalated(json!("served"))),
        ("goto".to_owned(), light(json!(200))),
        ("request".to_owned(), light(json!(200))),
        ("close".to_owned(), light(json!("served"))),
    ]);
    let expected_lines: Vec<String> = [
        "listing light_browser compared",
        "listing light_browser compared",
        "listing light_browser compared",
        "listing light_browser compared",
        "listing light_browser compared",
        "listing light_browser compared",
        "listing browser escalation locator.click",
        "listing light_browser compared",
        "listing light_browser compared",
        "listing light_browser compared",
    ]
    .map(str::to_owned)
    .to_vec();
    let lines = chosen(&env, "light-table-auto", &["listing"]);
    let not_once: Vec<&Value> = ended
        .iter()
        .filter(|outcome| outcome[1] != "succeeded" || outcome[3] != 1)
        .collect();
    assert_eq!(
        (seen, not_once, lines.get(9..).map(<[String]>::to_vec)),
        (expected_seen, Vec::<&Value>::new(), Some(expected_lines))
    );
}

/// A Run that allows the light-browser tier and sets a proxy fails its
/// start with `capability_unavailable` naming `fetch.light_browser`:
/// Lightpanda's bridge connects to sites directly, so its requests would
/// show the site the machine's own address the proxy hides (#1640). The
/// site receives no request from Lightpanda, through the proxy or not.
///
/// Covers: `setting:fetch.light_browser`, `setting:proxy.server`, `error:capability_unavailable`
#[test]
fn a_run_allowing_the_light_browser_beside_a_proxy_fails_its_start() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let proxy = format!(
        "http://{}",
        proving_ground.description().fixtures.proxies["open"]
    );
    let mut params = json!({
        "run_id": "light-proxied",
        "seeds": seeds(&proving_ground, &[("/blog/1", "listing")]),
        "labels": { "listing": {} },
        "settings": settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "light_browser", "light_browser": true },
                "proxy": { "server": proxy },
            }),
        ),
    });
    params["settings"]["crawl"]["handler"] = json!({ "concurrency": 1 });

    engine.send(&json!({
        "jsonrpc": "2.0", "id": "start", "method": "crawl.start", "params": params,
    }));
    let refused = loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        if message["method"] == "crawl_request.handle" {
            engine.send(&json!({
                "jsonrpc": "2.0", "id": message["id"], "result": {},
            }));
        } else if message["id"] == "start" {
            if message.get("error").is_some() {
                break message["error"]["data"].clone();
            }
            engine.send(&json!({
                "jsonrpc": "2.0", "id": "finish", "method": "run.finish",
                "params": { "run_id": "light-proxied" },
            }));
        } else if message["id"] == "finish" {
            break Value::Null;
        }
    };
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    let from_lightpanda = proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| {
            serde_json::to_string(request)
                .unwrap()
                .contains("Lightpanda/")
        })
        .count();
    let relayed = observations["relays"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|relay| {
            relay["target"]
                .as_str()
                .is_some_and(|target| target.contains(HOST))
        })
        .count();
    assert_eq!(
        (&refused["code"], &refused["key"], from_lightpanda, relayed,),
        (
            &json!("capability_unavailable"),
            &json!("fetch.light_browser"),
            0,
            0
        ),
        "the requests Lightpanda sent reached the site past the proxy when the start was not refused"
    );
}

/// Runs a single forced `light_browser` HTTPS request to `host` on `pg` and
/// returns `(outcome.kind, first error code)`.
fn run_light_https(
    engine: &mut Attached,
    pg: &ProvingGround,
    run_id: &str,
    host: &str,
    accept_invalid: bool,
) -> (Value, Option<Value>) {
    let mut settings = json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "site_preferences": { "respect_robots_txt": false },
        "egress": { "private_ranges": [host] },
        "network": { "resolve": { host: [pg.address().ip().to_string()] } },
    });
    if accept_invalid {
        settings["tls"] = json!({ "accept_invalid_certs": { host: null } });
    }
    let seeds = [json!({
        "url": format!("https://{host}:{}/", pg.address().port()),
        "label": "page",
    })];
    let _ = crawl_declaring(
        engine,
        run_id,
        &seeds,
        &json!({ "page": {} }),
        &settings,
        &mut |_, _| json!({ "result": {} }),
    );
    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let outcome = &outcomes["result"]["outcomes"][0];
    (
        outcome["kind"].clone(),
        outcome["errors"]
            .as_array()
            .and_then(|errors| errors.first())
            .and_then(|error| error.get("code"))
            .cloned(),
    )
}

/// The light-browser bridge applies the same per-host TLS decisions as the
/// reqwest tier (`tls::SharedTrust`): an exception host (`expired.certificates.test`),
/// a pinned key (`trust_on_first_use` + key change -> `certificate_changed`),
/// and a client certificate (`client-certificate.certificates.test`) (issue 1657).
///
/// Covers: `story:5-120`, `story:4-34`, `setting:tls.accept_invalid_certs`, `setting:tls.client_certificates`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "sync test setup removes Chrome from the test's cache so forced light_browser runs directly"
)]
fn the_light_browser_bridge_applies_per_host_tls_exceptions_pins_and_client_certificates() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let other_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let (expired, mutual) = (
        "expired.certificates.test",
        "client-certificate.certificates.test",
    );
    let client_cert = proving_ground.client_certificate().unwrap();
    let cache = browser_cache_with_lightpanda(&env)
        .expect("Playwright's Chrome for Testing and the tests' Lightpanda are installed");
    for entry in std::fs::read_dir(cache.join("browser")).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().and_then(|name| name.to_str()) != Some("lightpanda") {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
    let ca_path = proving_ground.description().ca;
    let ca = ca_path.display();
    let start_engine = |config_toml: String| {
        env.user_configuration(&config_toml);
        crate::attached_with(&env, None, |command| {
            command
                .env(goodfetch_test_support::BROWSERS_PATH_VARIABLE, &cache)
                .env("LIGHT_CLIENT_KEY", &client_cert.key);
        })
    };

    let mut plain = start_engine(format!("tls.trusted_cas.\"{mutual}\" = ['{ca}']\n"));
    let without_exception = run_light_https(
        &mut plain,
        &proving_ground,
        "tls-expired-no",
        expired,
        false,
    );
    let _ = run_light_https(&mut plain, &proving_ground, "tls-mtls-no", mutual, false);
    let client_certs_without = proving_ground.observations().unwrap()["client_certificates"]
        .as_array()
        .map_or(0, Vec::len);
    assert!(plain.finished());

    let cert_path = client_cert.certificate.display();
    let mut configured = start_engine(format!(
        "tls.trusted_cas.\"{mutual}\" = ['{ca}']\n\
         tls.client_certificates.\"{mutual}\" = {{ certificate = '{cert_path}', key = 'env:LIGHT_CLIENT_KEY' }}\n"
    ));
    let with_tofu = run_light_https(
        &mut configured,
        &proving_ground,
        "tls-expired-tofu",
        expired,
        true,
    );
    let key_changed = run_light_https(
        &mut configured,
        &other_ground,
        "tls-expired-changed",
        expired,
        true,
    );
    let with_client_cert = run_light_https(
        &mut configured,
        &proving_ground,
        "tls-mtls-ok",
        mutual,
        false,
    );
    let client_certs_with = proving_ground.observations().unwrap()["client_certificates"]
        .as_array()
        .map_or(0, Vec::len);
    assert!(configured.finished());

    assert_eq!(
        (
            without_exception,
            with_tofu,
            key_changed,
            with_client_cert,
            client_certs_without,
            client_certs_with >= 1,
        ),
        (
            (json!("failed"), Some(json!("certificate_invalid"))),
            (json!("succeeded"), None),
            (json!("failed"), Some(json!("certificate_changed"))),
            (json!("succeeded"), None),
            0,
            true,
        )
    );
}

/// Crawling `tiers.test/cross-host-refused` on `light_browser` drives the
/// real Lightpanda process through the egress bridge: the page itself is
/// served, while its inline script's cross-host fetch to the Proving ground's
/// loopback watched target is refused by the bridge and the target accepts no
/// connection (#1776).
///
/// Covers: `story:5-120`, `setting:fetch.light_browser`
#[test]
fn the_light_browser_bridge_refuses_a_scripts_cross_host_fetch_while_serving_the_page() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut handled: Vec<(Value, String)> = Vec::new();
    let report = crawl_declaring(
        &mut engine,
        "light-bridge-cross-host",
        &seeds(&proving_ground, &[("/cross-host-refused", "page")]),
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "light_browser", "light_browser": true } }),
        ),
        &mut |inside, handle| {
            let html = raw_html(inside, handle);
            handled.push((handle["tier"].clone(), html));
            json!({ "result": {} })
        },
    );
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    let target_connections = observations["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|connection| connection["listener"] == "target")
        .count();
    let lightpanda_served_page = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .any(|request| {
            request.target == "/cross-host-refused"
                && request
                    .header("user-agent")
                    .is_some_and(|ua| ua.contains("Lightpanda/"))
        });
    assert_eq!(handled.len(), 1, "expected one handled page: {report}");
    let (tier, html) = &handled[0];
    let result = html
        .split("class=\"fetch-result\"")
        .nth(1)
        .and_then(|rest| rest.split_once('>'))
        .and_then(|(_, after)| after.split('<').next())
        .unwrap_or_default();
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            tier,
            html.contains("<h1>cross-host-refused</h1>"),
            lightpanda_served_page,
            target_connections,
        ),
        (&json!("finished"), &json!("light_browser"), true, true, 0),
        "html={html}"
    );
    assert!(
        result == "refused" || result == "status 403",
        "expected the script's cross-host fetch to be refused (got `{result}`, html={html})"
    );
}

/// On a forced `light_browser` tier, `lightpanda serve` runs as a live CDP
/// server (one process per Session, reused across its pages) through
/// `goodfetch-cdp` and `goodfetch-page`: `page.evaluate`,
/// `page.wait_for_function` and `page.reload` all answer without
/// `browser_required` (issue 1653).
///
/// Covers: `story:5-120`, `setting:fetch.light_browser`, `operation:page.evaluate`, `operation:page.wait_for_function`, `operation:page.reload`
#[test]
fn a_forced_light_browser_serves_evaluate_wait_for_function_and_reload_on_one_process_per_session()
{
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut sessions = std::collections::BTreeSet::new();
    let mut summary = Vec::new();
    let report = crawl_declaring(
        &mut engine,
        "light-live-cdp",
        &seeds(
            &proving_ground,
            &[("/blog/1", "listing"), ("/blog/2", "listing")],
        ),
        &json!({ "listing": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "light_browser", "light_browser": true },
                "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
            }),
        ),
        &mut |inside, handle| {
            let page_id = &handle["page_id"];
            let eval_before = inside.call(
                "page.evaluate",
                &json!({
                    "page_id": page_id,
                    "function": "() => { window.__light_marker = 'set'; return document.querySelectorAll('li.item').length; }",
                }),
            );
            let waited = inside.call(
                "page.wait_for_function",
                &json!({ "page_id": page_id, "function": "() => window.__light_marker === 'set'" }),
            );
            let reloaded = inside.call("page.reload", &json!({ "page_id": page_id }));
            let eval_after = inside.call(
                "page.evaluate",
                &json!({
                    "page_id": page_id,
                    "function": "() => ({ cleared: window.__light_marker === undefined, items: document.querySelectorAll('li.item').length })",
                }),
            );
            sessions.insert(handle["session_id"].as_str().unwrap_or_default().to_owned());
            summary.push((
                path_of(handle["crawl_request"]["url"].as_str().unwrap()),
                handle["tier"].clone(),
                eval_before["result"]["value"].clone(),
                waited["result"]["value"].clone(),
                reloaded["result"]["response"]["status"].clone(),
                eval_after["result"]["value"].clone(),
            ));
            json!({ "result": {} })
        },
    );
    let received = proving_ground.received_requests().unwrap();
    assert!(engine.finished());

    let lightpanda_requests = received
        .of_the_case()
        .filter(|request| {
            matches!(request.target.as_str(), "/blog/1" | "/blog/2")
                && request
                    .header("user-agent")
                    .is_some_and(|ua| ua.contains("Lightpanda/"))
        })
        .count();
    let expected = |path: &str| {
        (
            path.to_owned(),
            json!("light_browser"),
            json!(3),
            json!(true),
            json!(200),
            json!({ "cleared": true, "items": 3 }),
        )
    };
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            sessions.len(),
            lightpanda_requests,
            summary
        ),
        (
            &json!("finished"),
            1,
            4,
            vec![expected("/blog/1"), expected("/blog/2")]
        )
    );
}

/// On forced `light_browser`, `on_light` enforces the browser navigation gate
/// (`browser_stop` -> `skipped` with `out_of_scope`, never generic
/// `navigation_failed`) and detaches its `LightPage` via its drop guard when
/// an attempt's lease expires mid-handler, so Lightpanda's single open-page
/// slot never leaks and the retry on the same Session succeeds (issues 1604
/// and 1653).
///
/// Covers: `story:5-120`, `story:5-124`
#[test]
fn light_browser_gates_redirects_and_recovers_its_page_slot_after_lease_cancellation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let out_of_scope_url = proving_ground.url("fetch-edge.test", "/redirect/cross-origin");
    let target_url = proving_ground.url("fetch-edge.test", "/target");

    engine.send(&json!({
        "jsonrpc": "2.0", "id": "start", "method": "crawl.start",
        "params": {
            "run_id": "light-gate-and-cancel",
            "seeds": [
                { "url": out_of_scope_url, "label": "page" },
                { "url": target_url, "label": "page" },
            ],
            "labels": { "page": {} },
            "settings": settings(&proving_ground, &json!({
                "fetch": { "tier": "light_browser", "light_browser": true },
                "crawl": {
                    "scope": { "strategy": "same_hostname" },
                    "handler": { "concurrency": 1 },
                    "retry": { "max": 1 },
                },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "timeout": { "handler": 500 },
            })),
        },
    }));

    let mut target_attempts = 0_u32;
    let mut handled_sessions = Vec::new();
    loop {
        let message = engine.next().expect("engine closed before crawl finished");
        if message["id"] == "start" {
            assert!(message.get("result").is_some(), "{message}");
            engine.send(&json!({
                "jsonrpc": "2.0", "id": "finish", "method": "run.finish",
                "params": { "run_id": "light-gate-and-cancel" },
            }));
        } else if message["id"] == "finish" {
            assert!(message.get("result").is_some(), "{message}");
            break;
        } else if message["method"] == "crawl_request.handle" {
            target_attempts += 1;
            handled_sessions.push(
                message["params"]["session_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            if target_attempts == 1 {
                // Leave attempt 1 unanswered until `timeout.handler` cancels
                // `on_light` mid-await; the drop guard releases the 1-permit slot.
                continue;
            }
            engine.send(&json!({
                "jsonrpc": "2.0", "id": message["id"], "result": {},
            }));
        }
    }

    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "light-gate-and-cancel" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    let by_path: std::collections::BTreeMap<String, Value> = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {outcomes}"))
        .iter()
        .map(|outcome| {
            let url = outcome["request"]["url"].as_str().unwrap_or_default();
            (path_of(url), outcome.clone())
        })
        .collect();

    assert_eq!(
        (
            &by_path["/redirect/cross-origin"]["kind"],
            &by_path["/redirect/cross-origin"]["reason"],
            &by_path["/target"]["kind"],
            target_attempts,
            handled_sessions.len(),
        ),
        (
            &json!("skipped"),
            &json!("out_of_scope"),
            &json!("succeeded"),
            2,
            2
        ),
        "{by_path:?}"
    );
    assert_eq!(
        handled_sessions[0], handled_sessions[1],
        "retry must reuse the same Lightpanda Session without deadlocking its 1-permit slot"
    );
}

/// Multiplexes JSON-RPC replies on one [`Attached`] engine while servicing
/// incoming `crawl_request.handle` requests whose handler issues nested calls
/// such as `page.formats`, buffering any outer reply that arrives first.
struct LightClient<'a> {
    engine: &'a mut Attached,
    pending: std::collections::HashMap<String, Value>,
}

impl<'a> LightClient<'a> {
    fn new(engine: &'a mut Attached) -> Self {
        Self {
            engine,
            pending: std::collections::HashMap::new(),
        }
    }

    fn call_nested(&mut self, id: &str, method: &str, params: &Value) -> Value {
        self.engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            if let Some(reply) = self.pending.remove(id) {
                return reply;
            }
            let message = self
                .engine
                .next()
                .expect("the engine closed before replying to nested call");
            if message.get("method").is_none()
                && let Some(reply_id) = message["id"].as_str()
            {
                if reply_id == id {
                    return message;
                }
                self.pending.insert(reply_id.to_owned(), message);
            } else if message["method"] == "crawl_request.handle" {
                panic!("unexpected nested crawl_request.handle while awaiting `{id}`: {message}");
            }
        }
    }

    fn call(
        &mut self,
        id: &str,
        method: &str,
        params: &Value,
        handler: &mut impl FnMut(&mut Self, &Value) -> Value,
    ) -> Value {
        self.engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            if let Some(reply) = self.pending.remove(id) {
                return reply;
            }
            let message = self
                .engine
                .next()
                .expect("the engine closed before replying to call");
            if message["method"] == "crawl_request.handle" {
                let mut reply = handler(self, &message["params"]);
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = message["id"].clone();
                self.engine.send(&reply);
            } else if message.get("method").is_none()
                && let Some(reply_id) = message["id"].as_str()
            {
                if reply_id == id {
                    return message;
                }
                self.pending.insert(reply_id.to_owned(), message);
            }
        }
    }

    fn is_quiet_for(&mut self, duration: std::time::Duration) -> bool {
        self.engine.is_quiet_for(duration)
    }
}

/// Persisted `revisits` row fields inspected after a real Lightpanda Continuous
/// crawl ends.
#[derive(Debug, PartialEq, Eq)]
struct LightRevisitRow {
    last_tier: Option<String>,
    has_signature: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    visits: i64,
    changes: i64,
    consecutive_gone: i64,
    next_visit_at: Option<i64>,
}

/// End-to-end Continuous crawl Revisit proof against real Lightpanda and the
/// Proving ground (Spec #5154, #5172; ADR 0139): persists
/// `last_tier = "light_browser"`, computes real rendered-DOM `Page signature`
/// and skips unchanged Revisits with zero handler execution on pass 2, strips
/// validators while emitting `revisit_browser_signature`, and ends `gone` on
/// HTTP 404 and HTTP 410 Revisits without invoking the handler.
///
/// Covers: `story:5-120`, `setting:fetch.light_browser`
#[test]
fn light_browser_continuous_revisit_persists_last_tier_skips_unchanged_and_ends_gone_on_404_and_410()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let run_id = "light-continuous-revisit";

    let blog_url = proving_ground.url(HOST, "/blog/1");
    let gone_404_url = proving_ground.url("statuses.test", "/errors/404");
    let gone_410_url = proving_ground.url("statuses.test", "/errors/410");

    let mut handled: Vec<(String, Value, usize)> = Vec::new();
    let mut format_calls = 0_u32;
    let mut on_handle = |client: &mut LightClient<'_>, handle: &Value| {
        let path = path_of(handle["crawl_request"]["url"].as_str().unwrap_or_default());
        let item_count = if path == "/blog/1" {
            format_calls += 1;
            let reply = client.call_nested(
                &format!("formats-{format_calls}"),
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "html": { "kind": "raw" } } }),
            );
            let html = reply["result"]["html"]
                .as_str()
                .unwrap_or_else(|| panic!("no HTML: {reply}"));
            texts(html, "<li class=\"item\">").len()
        } else {
            0
        };
        handled.push((path, handle["tier"].clone(), item_count));
        json!({ "result": {} })
    };

    let (report, outcomes) = {
        let mut client = LightClient::new(&mut engine);
        let started = client.call(
            "start",
            "crawl.start",
            &json!({
                "run_id": run_id,
                "seeds": [
                    { "url": blog_url, "label": "listing" },
                    { "url": gone_404_url, "label": "gone_page" },
                    { "url": gone_410_url, "label": "gone_page" },
                ],
                "labels": {
                    "listing": {},
                    "gone_page": {},
                },
                "settings": settings(&proving_ground, &json!({
                    "crawl": {
                        "continuous": { "enabled": true },
                        "handle_statuses": [404, 410],
                        "handler": { "concurrency": 1 },
                    },
                    "fetch": { "tier": "light_browser", "light_browser": true },
                    "consent": { "handling": "off" },
                    "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
                    "site_preferences": { "respect_robots_txt": false },
                    "revisit": {
                        "policy": { "kind": "every", "interval": 1_000 },
                        "change_check": "conditional+signature",
                        "on_unchanged": "skip",
                        "gone_after": 1,
                    },
                })),
            }),
            &mut on_handle,
        );
        assert!(started.get("result").is_some(), "{started}");

        let mut settled = false;
        let mut last_progress = Value::Null;
        for poll in 1..=400_u64 {
            let progress = client.call(
                &format!("progress-{poll}"),
                "run.progress",
                &json!({ "run_id": run_id }),
                &mut on_handle,
            );
            let idle = progress["result"]["idle"].as_bool().unwrap_or(false);
            let unchanged = progress["result"]["requests"]["unchanged"]
                .as_u64()
                .unwrap_or(0);
            let gone = progress["result"]["requests"]["gone"].as_u64().unwrap_or(0);
            if idle && unchanged >= 1 && gone >= 2 {
                settled = true;
                break;
            }
            last_progress = progress;
            let _ = client.is_quiet_for(std::time::Duration::from_millis(150));
        }
        assert!(
            settled,
            "timed out waiting for real Lightpanda revisits to settle (handled={handled:?}, progress={last_progress})"
        );

        let report = client.call(
            "finish",
            "run.finish",
            &json!({ "run_id": run_id }),
            &mut on_handle,
        );
        let outcomes = client.call(
            "outcomes",
            "run.outcomes",
            &json!({ "run_id": run_id }),
            &mut on_handle,
        );
        (report, outcomes)
    };
    let received = proving_ground.received_requests().unwrap();
    assert!(engine.finished());

    // Handler ran exactly once per URL (pass 1 only): zero handler calls on
    // pass-2 unchanged /blog/1 revisit or on 404/410 revisits.
    handled.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        handled,
        vec![
            ("/blog/1".to_owned(), json!("light_browser"), 3),
            ("/errors/404".to_owned(), json!("light_browser"), 0),
            ("/errors/410".to_owned(), json!("light_browser"), 0),
        ],
        "pass-2 unchanged revisit and 404/410 revisits must not re-invoke the handler"
    );

    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert_eq!(
        report["result"]["requests"]["unchanged"],
        json!(1),
        "{report}"
    );
    assert!(
        report["result"]["freshness"]["unchanged"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "expected freshness.unchanged >= 1 in report: {report}"
    );
    let warnings = report["result"]["warnings"]
        .as_array()
        .expect("report warnings array");
    assert!(
        warnings
            .iter()
            .any(|warning| warning["code"] == "revisit_browser_signature"),
        "expected revisit_browser_signature warning in report: {warnings:?}"
    );

    let outcome_kinds: std::collections::BTreeMap<String, Value> = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {outcomes}"))
        .iter()
        .map(|outcome| {
            let path = path_of(outcome["request"]["url"].as_str().unwrap_or_default());
            (path, outcome["kind"].clone())
        })
        .collect();
    assert_eq!(
        outcome_kinds,
        std::collections::BTreeMap::from([
            ("/blog/1".to_owned(), json!("unchanged")),
            ("/errors/404".to_owned(), json!("gone")),
            ("/errors/410".to_owned(), json!("gone")),
        ]),
        "{outcomes}"
    );

    // Inspect persisted `revisits` rows in run.sqlite.
    let conn = crate::run_file(&env, run_id);
    let mut stmt = conn
        .prepare_cached(
            "SELECT identity, last_tier, signature, etag, last_modified, visits, changes, consecutive_gone, next_visit_at FROM revisits",
        )
        .unwrap();
    let rows: std::collections::BTreeMap<String, LightRevisitRow> = stmt
        .query_map([], |row| {
            let identity: String = row.get(0)?;
            let signature: Option<String> = row.get(2)?;
            Ok((
                path_of(&identity),
                LightRevisitRow {
                    last_tier: row.get(1)?,
                    has_signature: signature.as_deref().is_some_and(|s| !s.is_empty()),
                    etag: row.get(3)?,
                    last_modified: row.get(4)?,
                    visits: row.get(5)?,
                    changes: row.get(6)?,
                    consecutive_gone: row.get(7)?,
                    next_visit_at: row.get(8)?,
                },
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    let blog = &rows["/blog/1"];
    assert_eq!(blog.last_tier.as_deref(), Some("light_browser"), "{blog:?}");
    assert!(
        blog.has_signature,
        "expected persisted Page signature: {blog:?}"
    );
    assert!(
        blog.etag.is_none() && blog.last_modified.is_none(),
        "light_browser must not persist HTTP validators: {blog:?}"
    );
    assert!(
        blog.visits >= 2,
        "expected at least 2 visits on /blog/1: {blog:?}"
    );
    assert_eq!(
        blog.changes, 1,
        "unchanged revisit must keep changes = 1: {blog:?}"
    );

    let gone_404 = &rows["/errors/404"];
    assert_eq!(
        gone_404.last_tier.as_deref(),
        Some("light_browser"),
        "{gone_404:?}"
    );
    assert_eq!(gone_404.consecutive_gone, 1, "{gone_404:?}");
    assert!(
        gone_404.next_visit_at.is_none(),
        "gone 404 URL must stop scheduling revisits: {gone_404:?}"
    );

    let gone_410 = &rows["/errors/410"];
    assert_eq!(
        gone_410.last_tier.as_deref(),
        Some("light_browser"),
        "{gone_410:?}"
    );
    assert_eq!(gone_410.consecutive_gone, 1, "{gone_410:?}");
    assert!(
        gone_410.next_visit_at.is_none(),
        "gone 410 URL must stop scheduling revisits: {gone_410:?}"
    );

    // Verify real Lightpanda served every pass against the Proving ground.
    let lightpanda_hits = |target: &str| {
        received
            .of_the_case()
            .filter(|req| {
                req.target == target
                    && req
                        .header("user-agent")
                        .is_some_and(|ua| ua.contains("Lightpanda/"))
            })
            .count()
    };
    assert!(
        lightpanda_hits("/blog/1") >= 2,
        "expected >= 2 Lightpanda requests to /blog/1, saw {}",
        lightpanda_hits("/blog/1")
    );
    assert_eq!(
        lightpanda_hits("/errors/404"),
        2,
        "expected initial + gone revisit from Lightpanda to /errors/404"
    );
    assert_eq!(
        lightpanda_hits("/errors/410"),
        2,
        "expected initial + gone revisit from Lightpanda to /errors/410"
    );
}
