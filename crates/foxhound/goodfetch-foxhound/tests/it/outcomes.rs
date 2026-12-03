//! Live readers of a crawl's outcomes on Foxhound's Daemon against the
//! Proving ground (ADRs 0102 and 0103):
//!
//! - A reader that stalls never slows the crawl (spec #213's Seam 1): one
//!   Connection drives a crawl of `scale.test` items while another asks for
//!   outcomes again and again and never reads an answer. No test asserts
//!   elapsed time: the throughput shown is that every page went through
//!   while the reader held its answers unread.
//! - A reader started with `kinds: ["skipped", "blocked"]` and `after: "now"`
//!   before the crawl's refusals receives, as each commits, a crawl request
//!   that robots.txt disallows as `skipped` with `robots_txt`, and a
//!   blocked crawl request as `blocked` with its Block cause, and receives
//!   no succeeded or earlier outcome (CO-11, story 6-238).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::path::Path;

use goodfetch_test_client::DaemonClient;
use goodfetch_test_support::{DAEMON_DEADLINE, Daemon, ProvingGround, TestEnv};
use serde_json::{Value, json};

use crate::on_the_daemon;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The Proving ground's seed.
const SEED: u64 = 1545;

/// How many `scale.test` items the crawl fetches: more than the handler
/// concurrency, so the crawl leases its work items again and again while
/// the reader stalls.
const PAGES: u64 = 200;

/// How many reads the stalled reader sends: their answers, each up to 200
/// outcomes, fill its socket many times over.
const STALLED_READS: usize = 64;

/// Covers: story:3-149, operation:run.outcomes
#[test]
fn a_reader_that_stalls_does_not_hold_back_a_crawl_of_the_proving_ground() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let daemon = Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let mut crawler = on_the_daemon(&daemon);
    let mut stalled = on_the_daemon(&daemon);
    let seeds: Vec<Value> = (1..=PAGES)
        .map(|item| {
            json!({ "url": proving_ground.url("scale.test", &format!("/items/{item}")), "label": "item" })
        })
        .collect();
    let mut handler = |ctx: &mut crate::site::HandlerContext<'_>, params: &Value| {
        let url = params["crawl_request"]["url"].as_str().unwrap();
        ctx.push(params, "items", json!({ "url": url }));
        Some(json!({ "result": {} }))
    };
    crate::site::call_handling(
        &mut crawler,
        "start",
        "crawl.start",
        &json!({
            "run_id": "scale",
            "seeds": seeds,
            "datasets": [{ "name": "items" }],
            "settings": crate::fetch_tiers::settings(
                &proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "politeness": { "domain": { "delay": 0 } },
                }),
            ),
            "labels": { "item": {} },
        }),
        &mut handler,
    );
    for read in 0..STALLED_READS {
        stalled.send(&json!({
            "jsonrpc": "2.0", "id": read, "method": "run.outcomes", "params": { "run_id": "scale" },
        }));
    }

    let report = crate::site::call_handling(
        &mut crawler,
        "finish",
        "run.finish",
        &json!({ "run_id": "scale" }),
        &mut handler,
    );
    let fetched = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scale.test")
        .count();
    let mut prefixes = 0;
    for _ in 0..STALLED_READS {
        let answer = stalled.next().expect("the Daemon closed");
        let positions: Vec<u64> = answer["result"]["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|outcome| outcome["position"].as_u64().unwrap())
            .collect();
        let count = u64::try_from(positions.len()).unwrap();
        if count > 0 && positions == (1..=count).collect::<Vec<_>>() {
            prefixes += 1;
        }
    }
    let read = stalled.call_handling(
        "all",
        "run.outcomes",
        &json!({ "run_id": "scale", "kinds": ["succeeded"] }),
        &mut |_| Some(json!({ "result": {} })),
    );
    drop((crawler, stalled));
    daemon.stop(&env).unwrap();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            fetched,
            prefixes,
            read["result"]["outcomes"].as_array().unwrap().len(),
            &read["result"]["ended"],
        ),
        (
            &json!("finished"),
            usize::try_from(PAGES).unwrap(),
            STALLED_READS,
            usize::try_from(PAGES).unwrap(),
            &json!(true),
        )
    );
}

#[derive(Debug, PartialEq)]
struct LiveRefusalPage {
    id: Value,
    outcomes: Vec<(Value, Value, Value, Value)>,
    ended: Value,
}

impl LiveRefusalPage {
    fn one(id: &str, url: &str, kind: &str, reason: Value, cause: Value) -> Self {
        Self {
            id: json!(id),
            outcomes: vec![(json!(url), json!(kind), reason, cause)],
            ended: json!(false),
        }
    }

    fn ended(id: &str) -> Self {
        Self {
            id: json!(id),
            outcomes: Vec::new(),
            ended: json!(true),
        }
    }
}

fn live_refusal_page(answer: &Value) -> LiveRefusalPage {
    let outcomes = answer["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|outcome| {
            (
                outcome["request"]["url"].clone(),
                outcome["kind"].clone(),
                outcome["reason"].clone(),
                outcome["cause"].clone(),
            )
        })
        .collect();
    LiveRefusalPage {
        id: answer["id"].clone(),
        outcomes,
        ended: answer["result"]["ended"].clone(),
    }
}

fn send_refusal_reader(reader: &mut DaemonClient, id: &str, after: &Value) {
    reader.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "run.outcomes",
        "params": {
            "run_id": "refusals",
            "kinds": ["skipped", "blocked"],
            "after": after,
        },
    }));
}

fn flush_refusal_reader(reader: &mut DaemonClient) -> Value {
    reader.send(&json!({
        "jsonrpc": "2.0",
        "id": "sync-reader",
        "method": "run.failed_requests",
        "params": { "run_id": "refusals" },
    }));
    reader.next().expect("the Daemon closed before sync-reader")
}

fn add_page_seed(
    crawler: &mut DaemonClient,
    id: &str,
    url: &str,
    handler: &mut impl FnMut(&Value) -> Option<Value>,
) {
    let added = crawler.call_handling(
        id,
        "run.add_seed",
        &json!({ "run_id": "refusals", "seed": { "url": url, "label": "page" } }),
        handler,
    );
    assert_eq!(added["result"]["kind"], "added", "{added}");
}

fn start_refusals_crawl(
    crawler: &mut DaemonClient,
    proving_ground: &ProvingGround,
    seeds: &[&str],
    handler: &mut impl FnMut(&Value) -> Option<Value>,
) -> (u64, Vec<(Value, Value, Value)>) {
    let seed_entries: Vec<Value> = seeds
        .iter()
        .map(|url| json!({ "url": url, "label": "page" }))
        .collect();
    crawler.call_handling(
        "start",
        "crawl.start",
        &json!({
            "run_id": "refusals",
            "seeds": seed_entries,
            "settings": crate::fetch_tiers::settings(
                proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "crawl": { "keep_alive": true, "scope": { "strategy": "all" } },
                }),
            ),
            "labels": { "page": {} },
        }),
        handler,
    );
    let mut next = 0u64;
    let mut initial_outcomes = Vec::new();
    while initial_outcomes.len() < seeds.len() {
        let page = crawler.call_handling(
            "initial",
            "run.outcomes",
            &json!({ "run_id": "refusals", "after": next }),
            handler,
        );
        for outcome in page["result"]["outcomes"].as_array().unwrap() {
            initial_outcomes.push((
                outcome["request"]["url"].clone(),
                outcome["kind"].clone(),
                outcome["reason"].clone(),
            ));
        }
        next = page["result"]["next"].as_u64().unwrap();
    }
    initial_outcomes.sort_by(|left, right| left.0.as_str().cmp(&right.0.as_str()));
    (next, initial_outcomes)
}

fn observed_refusal_requests(proving_ground: &ProvingGround) -> (Vec<String>, usize) {
    let received = proving_ground.received_requests().unwrap();
    let policy_paths = received
        .of_the_case()
        .filter(|request| request.host == "1.access-policy.test")
        .map(|request| request.target.as_str().to_owned())
        .collect();
    let blocked_hits = received
        .of_the_case()
        .filter(|request| request.host == "access.test" && request.target == "/corpus/interstitial")
        .count();
    (policy_paths, blocked_hits)
}

/// A reader started with `run.outcomes({ kinds: ["skipped", "blocked"],
/// after: "now" })` before a keep-alive crawl's refusals receives, as each
/// commits, a crawl request that robots.txt disallows as `skipped` with
/// `robots_txt` and a Challenge page under forced `fetch.tier: http` as
/// `blocked` with its Block cause (`challenge`), while receiving neither
/// earlier outcomes nor succeeded outcomes committed after `now`.
///
/// Covers: story:6-238, operation:run.outcomes, operation:run.add_seed
#[test]
fn a_live_outcomes_reader_follows_robots_txt_and_blocked_refusals_with_their_reasons() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 2388).unwrap();
    let daemon = Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let mut crawler = on_the_daemon(&daemon);
    let mut reader = on_the_daemon(&daemon);

    let initial_allowed = proving_ground.url("1.access-policy.test", "/catalog/1");
    let earlier_disallowed = proving_ground.url("1.access-policy.test", "/private/catalog/0");
    let later_allowed = proving_ground.url("1.access-policy.test", "/catalog/2");
    let disallowed = proving_ground.url("1.access-policy.test", "/private/catalog/1");
    let blocked = proving_ground.url("access.test", "/corpus/interstitial");

    let mut served_urls: Vec<String> = Vec::new();
    let mut handler = |params: &Value| {
        let url = params["crawl_request"]["url"].as_str().unwrap().to_owned();
        served_urls.push(url);
        Some(json!({ "result": {} }))
    };

    let (initial_next, initial_outcomes) = start_refusals_crawl(
        &mut crawler,
        &proving_ground,
        &[&initial_allowed, &earlier_disallowed],
        &mut handler,
    );
    send_refusal_reader(&mut reader, "live-robots", &json!("now"));
    // Flush `reader` while the crawl is idle so `live-robots` is dispatched
    // before `later_allowed` commits a post-`now` `succeeded` outcome that the
    // refusal reader must skip.
    let synced = flush_refusal_reader(&mut reader);

    add_page_seed(&mut crawler, "add-allowed", &later_allowed, &mut handler);
    let succeeded = crawler.call_handling(
        "wait-allowed",
        "run.outcomes",
        &json!({ "run_id": "refusals", "kinds": ["succeeded"], "after": initial_next }),
        &mut handler,
    );

    add_page_seed(&mut crawler, "add-robots", &disallowed, &mut handler);
    let robots_page = reader
        .next()
        .expect("the Daemon closed before robots_txt outcome");

    send_refusal_reader(&mut reader, "live-blocked", &robots_page["result"]["next"]);
    add_page_seed(&mut crawler, "add-blocked", &blocked, &mut handler);
    let blocked_page = reader
        .next()
        .expect("the Daemon closed before blocked outcome");

    let report = crawler.call_handling(
        "finish",
        "run.finish",
        &json!({ "run_id": "refusals" }),
        &mut handler,
    );
    send_refusal_reader(&mut reader, "live-end", &blocked_page["result"]["next"]);
    let tail = reader.next().expect("the Daemon closed before ended page");
    let (policy_paths, blocked_hits) = observed_refusal_requests(&proving_ground);
    drop((crawler, reader));
    daemon.stop(&env).unwrap();

    assert_eq!(
        (
            initial_outcomes,
            &synced["id"],
            &succeeded["result"]["outcomes"][0]["request"]["url"],
            live_refusal_page(&robots_page),
            live_refusal_page(&blocked_page),
            live_refusal_page(&tail),
            &report["result"]["lifecycle"],
            served_urls,
            policy_paths,
            blocked_hits,
        ),
        (
            vec![
                (json!(initial_allowed), json!("succeeded"), Value::Null),
                (
                    json!(earlier_disallowed),
                    json!("skipped"),
                    json!("robots_txt"),
                ),
            ],
            &json!("sync-reader"),
            &json!(later_allowed),
            LiveRefusalPage::one(
                "live-robots",
                &disallowed,
                "skipped",
                json!("robots_txt"),
                Value::Null,
            ),
            LiveRefusalPage::one(
                "live-blocked",
                &blocked,
                "blocked",
                Value::Null,
                json!("challenge"),
            ),
            LiveRefusalPage::ended("live-end"),
            &json!("finished"),
            vec![initial_allowed, later_allowed],
            vec!["/catalog/1".to_owned(), "/catalog/2".to_owned()],
            1,
        )
    );
}
