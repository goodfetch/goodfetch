//! Browser-fetch (spec #579; ADR 0020; pitfall H20), on Foxhound's
//! executable against the Proving ground and Chrome for Testing: a Session
//! that may move to the browser, any Session under `fetch.tier: auto`,
//! sends its HTTP tier's requests from inside its pool Session's browser
//! context, so the cookies a page set in the browser are sent by the HTTP
//! tier's next request in the same Session and by no other Session (the
//! tier parity of cookies, Foxhound's half), and the site sees one TLS
//! fingerprint across both tiers. A body cut once the browser read it fails
//! each attempt on the browser-fetch tier and the browser tier (#1732).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests serve a loopback HTTP fixture on OS threads and read recorded WARC files synchronously (ADR 0060)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "loopback HTTP fixture listens outside the engine (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use goodfetch_test_client::Attached;
pub(crate) use goodfetch_test_client::contexts_created;
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, browser_cache};
use rstest::rstest;
use serde_json::{Value, json};

use crate::attached_with;
use crate::frontier::{Inside, crawl_declaring, crawl_from};

/// The Proving ground's seed.
const SEED: u64 = 769;

/// The host of the `access` family's corpus pages.
const HOST: &str = "access.test";

/// An engine whose pages launch Chrome for Testing from the test's cache.
fn engine(env: &TestEnv) -> Attached {
    engine_silent_for(env, Duration::from_secs(60))
}

/// [`engine`], whose messages may be `silent` apart.
fn engine_silent_for(env: &TestEnv, silent: Duration) -> Attached {
    let cache = browser_cache(env).expect("Playwright's Chrome for Testing is installed");
    attached_with(env, Some(silent), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    })
}

/// The settings of a crawl that reaches every host of `proving_ground` on
/// `tier`, one Session in each pool at a time, its HTTP sent from the
/// browser under `auto` (`fetch.http_from: browser`, whose default is
/// `learned` since issue 3106; a forced tier ignores it).
fn settings(proving_ground: &ProvingGround, tier: &str) -> Value {
    let resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    json!({
        "network": { "resolve": resolve },
        // The egress relay judges a mapping's answers as any other.
        "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
        "fetch": { "tier": tier, "http_from": "browser" },
        "session": { "pool": { "max_size": 1 } },
    })
}

/// A seed of `label` at `path` of the corpus.
fn seed(proving_ground: &ProvingGround, path: &str, label: &str) -> Value {
    json!({ "url": proving_ground.url(HOST, path), "label": label })
}

/// Each request the site received for a corpus article, in order: its
/// target and the cookies it carried.
fn articles(proving_ground: &ProvingGround) -> Vec<(String, Value)> {
    proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.target.starts_with("/corpus/article"))
        .map(|request| (request.target.clone(), json!(request.cookies)))
        .collect()
}

/// The handler: on a browser page of the Label `a` it sets the cookie
/// `who=a` once; it answers no Record.
fn handler(set: &mut bool) -> impl FnMut(&mut Inside<'_>, &Value) -> Value + '_ {
    move |inside, handle| {
        if handle["tier"] == "browser" && handle["crawl_request"]["label"] == "a" && !*set {
            *set = true;
            let _ = inside.call(
                "page.evaluate",
                &json!({
                    "page_id": handle["page_id"],
                    "function": "() => { document.cookie = 'who=a; path=/'; }",
                }),
            );
        }
        json!({ "result": {} })
    }
}

/// Under `auto`, each of a Label's first requests is a sample: its run on
/// `http`, then on `browser`. The cookie the first sample's browser page
/// set is sent by the `http` run of the Label's next request, in the same
/// pool Session, and never by a request of the Label `b`, whose pool is
/// its own.
///
/// Covers: `story:5-123`, `story:5-121`
#[test]
fn a_cookie_the_browser_sample_set_is_sent_by_the_http_tiers_next_request_in_its_session_only() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let mut set = false;
    let finished = crawl_declaring(
        &mut engine,
        "cookie-parity",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "a"),
            seed(&proving_ground, "/corpus/article?n=2", "a"),
            seed(&proving_ground, "/corpus/article?n=3", "b"),
        ],
        &json!({
            "a": {},
            "b": { "settings": { "session": { "source": null } } },
        }),
        &settings(&proving_ground, "auto"),
        &mut handler(&mut set),
    );
    assert!(engine.finished());

    let who = json!([["who", "a"]]);
    let none = json!([]);
    assert_eq!(
        (articles(&proving_ground), &finished["result"]["lifecycle"]),
        (
            vec![
                // The first sample: on `http`, then on `browser`.
                ("/corpus/article?n=1".to_owned(), none.clone()),
                ("/corpus/article?n=1".to_owned(), none.clone()),
                // The next, after the browser page set its cookie.
                ("/corpus/article?n=2".to_owned(), who.clone()),
                ("/corpus/article?n=2".to_owned(), who),
                // Another Session's.
                ("/corpus/article?n=3".to_owned(), none.clone()),
                ("/corpus/article?n=3".to_owned(), none),
            ],
            &json!("finished")
        )
    );
}

/// A Session on a forced `browser_fetch` tier opens no page but the engine's
/// own, and is held to its browser's limits all the same: past them, each
/// next request goes out of a replacement browser.
///
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `setting:governor.browser.memory_cap`
#[rstest]
#[case::after_its_pages(json!({ "recycle_pages": 1 }))]
#[case::past_its_memory_cap(json!({ "memory_cap": 1 }))]
fn a_session_on_the_browser_fetch_tier_moves_off_its_recycled_browser(#[case] limit: Value) {
    let env = TestEnv::new();
    let memory_cap = limit.get("memory_cap").is_some();
    if memory_cap {
        env.user_configuration("governor.sample_interval = 50\n");
    }
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let mut settings = settings(&proving_ground, "browser_fetch");
    settings["consent"] = json!({ "handling": "off" });
    settings["governor"] = json!({ "browser": limit });
    settings["browser"]["cdp_command_log"] = json!(true);

    let mut handled = 0usize;
    let finished = crawl_declaring(
        &mut engine,
        "recycled",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "a"),
            seed(&proving_ground, "/corpus/article?n=2", "a"),
            seed(&proving_ground, "/corpus/article?n=3", "a"),
        ],
        &json!({ "a": {} }),
        &settings,
        &mut |inside, _| {
            handled += 1;
            if memory_cap && handled < 3 {
                inside
                    .engine()
                    .wait_for_governor_samples(&format!("sample-{handled}"), 2);
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            articles(&proving_ground).len(),
            contexts_created(&env, "recycled") >= 3,
        ),
        (&json!("finished"), 3, true),
        "{finished}"
    );
}

/// Each request of the Run `run_id` that ended unsuccessful, by URL: its
/// Error code, its network error and the timeout it names, if any.
fn failures(engine: &mut Attached, run_id: &str) -> BTreeMap<String, (Value, Value, Value)> {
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
        .filter(|outcome| !outcome["error"].is_null())
        .map(|outcome| {
            let error = &outcome["error"];
            (
                outcome["request"]["url"].as_str().unwrap().to_owned(),
                (
                    error["code"].clone(),
                    error["details"]["error"].clone(),
                    error["details"]["limit"]["key"].clone(),
                ),
            )
        })
        .collect()
}

/// The `Accept-Encoding` of each request `host` received, in order.
fn accept_encodings(proving_ground: &ProvingGround, host: &str) -> Vec<Value> {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.host.starts_with(host))
        .map(|request| {
            request
                .header("accept-encoding")
                .map_or(Value::Null, |value| json!(value))
        })
        .collect()
}

/// How many requests the site received for `target` on `host` so far.
fn requests_for(proving_ground: &ProvingGround, host: &str, target: &str) -> usize {
    proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host.starts_with(host) && request.target == target)
        .count()
}

/// The HTTPS URL of `ordinal.content-coding.test/page` on `proving_ground`.
fn coding_url(proving_ground: &ProvingGround, ordinal: u64) -> String {
    proving_ground
        .url(&format!("{ordinal}.content-coding.test"), "/page")
        .replacen("http://", "https://", 1)
}

/// The expected `navigation_failed` / `net::ERR_CONTENT_DECODING_FAILED` tuple.
fn content_coding_error() -> (Value, Value, Value) {
    (
        json!("navigation_failed"),
        json!("net::ERR_CONTENT_DECODING_FAILED"),
        Value::Null,
    )
}

/// Shared transport-conformance setup trusting the Proving ground CA for
/// `content-coding.test` under `auto` browser-fetch with retries off.
fn transport_conformance_settings(env: &TestEnv, proving_ground: &ProvingGround) -> Value {
    env.user_configuration(&format!(
        "tls.trusted_cas.\"content-coding.test\" = ['{}']\n",
        proving_ground.description().ca.display()
    ));
    let mut settings = settings(proving_ground, "auto");
    settings["site_preferences"] = json!({ "respect_robots_txt": false });
    settings["crawl"] = json!({ "retry": { "max": 0 } });
    settings
}

/// Checks that `content-coding` ordinals `3..=11` decoded or failed as Chrome
/// does over HTTPS, and that `http` and `browser` asked for the same codings
/// including `br` and `zstd`. Ordinals `1` and `2` are asserted separately in
/// `browser_fetch_rejects_corrupt_content_coding_ordinals_one_and_two` (#4467).
fn assert_content_codings(
    proving_ground: &ProvingGround,
    texts: &BTreeMap<String, Value>,
    failed: &BTreeMap<String, (Value, Value, Value)>,
) {
    let decoding_failed = content_coding_error();
    for ordinal in 3..=11 {
        let url = coding_url(proving_ground, ordinal);
        if [6, 7].contains(&ordinal) {
            assert_eq!(failed.get(&url), Some(&decoding_failed), "{url}");
        } else {
            let text = texts
                .get(&url)
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{url} not served: {failed:?}"));
            assert!(
                text.contains(&format!(
                    "Content coding page {ordinal}, decoded once and as labelled."
                )),
                "{url}: {text}"
            );
        }
    }
    assert_eq!(failed.len(), 2, "{failed:?}");
    let sampled: Vec<Vec<Value>> = [3, 4, 5, 8, 9, 10, 11]
        .into_iter()
        .map(|ordinal| accept_encodings(proving_ground, &format!("{ordinal}.content-coding.test")))
        .filter(|asked| asked.len() >= 2)
        .collect();
    assert!(
        !sampled.is_empty()
            && sampled.iter().all(|asked| {
                asked.iter().all(|coding| coding == &asked[0])
                    && asked[0]
                        .as_str()
                        .is_some_and(|value| value.contains("br") && value.contains("zstd"))
            }),
        "on `http` as on `browser`, with `br` and `zstd`: {sampled:?}"
    );
}

/// The transport conformance gate (pitfall H13's acceptance test) on
/// browser-fetch, the `http` tier of a Session that may move: content-coding
/// ordinals `3..=11`, fetched over `https://` with the Proving ground's
/// authority trusted through `tls.trusted_cas`, decode as the browser decodes
/// them, `br` and `zstd` included, the text served to the handler, or fail
/// with `navigation_failed` naming `net::ERR_CONTENT_DECODING_FAILED`, a body
/// compressed twice and labelled once included (ordinals `1` and `2` are split
/// into `browser_fetch_rejects_corrupt_content_coding_ordinals_one_and_two`
/// under #4467); the browser asks for its own codings, as its own navigation
/// does; a `page.request` asking for no redirect gets the 301 as it came,
/// nothing sent to its `Location`; and a page answering after 8 s ends at a
/// 1 s `timeout.first_byte` with `deadline_exceeded` naming it.
///
/// Covers: `story:5-121`, `story:5-128`, `setting:tls.trusted_cas`
#[test]
fn browser_fetch_passes_the_transport_conformance_gate() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let settings = transport_conformance_settings(&env, &proving_ground);
    let mut engine = engine(&env);
    let redirect = proving_ground.url("fetch-edge.test", "/redirect/301");

    let mut texts = BTreeMap::new();
    let mut redirected = None;
    let seeds: Vec<Value> = (3..=11)
        .map(|ordinal| json!({ "url": coding_url(&proving_ground, ordinal), "label": "page" }))
        .collect();
    let finished = crawl_declaring(
        &mut engine,
        "codings",
        &seeds,
        &json!({ "page": {} }),
        &settings,
        &mut |inside, handle| {
            if handle["tier"] != "http" {
                return json!({ "result": {} });
            }
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let read = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
            );
            texts.insert(url, read["result"]["markdown"].clone());
            if redirected.is_none() {
                let answer = inside.call(
                    "page.request",
                    &json!({ "page_id": handle["page_id"], "url": redirect, "max_redirects": 0 }),
                );
                redirected = Some((
                    answer["result"]["status"].clone(),
                    answer["result"]["headers"]["location"].is_string(),
                    requests_for(&proving_ground, "fetch-edge.test", "/target"),
                ));
            }
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let failed = failures(&mut engine, "codings");

    let mut slow = settings.clone();
    slow["timeout"] = json!({ "first_byte": 1_000 });
    let slow_url = proving_ground.url("6.incidents.test", "/catalog/2");
    let finished = crawl_declaring(
        &mut engine,
        "slow",
        &[json!({ "url": slow_url, "label": "page" })],
        &json!({ "page": {} }),
        &slow,
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let timed_out = failures(&mut engine, "slow");
    assert!(engine.finished());

    assert_content_codings(&proving_ground, &texts, &failed);
    assert_eq!(redirected, Some((json!(301), true, 0)));
    assert_eq!(
        timed_out.get(&slow_url),
        Some(&(
            json!("deadline_exceeded"),
            Value::Null,
            json!("timeout.first_byte")
        ))
    );
}

/// Content-coding ordinals `1` and `2` fail with `navigation_failed` naming
/// `net::ERR_CONTENT_DECODING_FAILED` on browser-fetch (ADR 0118, ADR 0119;
/// regression test for #4467, where `Fetch.getResponseBody` raced Chromium 156's
/// Mojo `DataPipe` close against `Fetch.continueResponse`).
#[test]
fn browser_fetch_rejects_corrupt_content_coding_ordinals_one_and_two() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let settings = transport_conformance_settings(&env, &proving_ground);
    let mut engine = engine(&env);

    let seeds: Vec<Value> = [1, 2]
        .into_iter()
        .map(|ordinal| json!({ "url": coding_url(&proving_ground, ordinal), "label": "page" }))
        .collect();
    let finished = crawl_declaring(
        &mut engine,
        "codings_corrupt",
        &seeds,
        &json!({ "page": {} }),
        &settings,
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let failed = failures(&mut engine, "codings_corrupt");
    assert!(engine.finished());

    let decoding_failed = content_coding_error();
    for ordinal in [1, 2] {
        let url = coding_url(&proving_ground, ordinal);
        assert_eq!(failed.get(&url), Some(&decoding_failed), "{url}");
    }
    assert_eq!(failed.len(), 2, "{failed:?}");
}

/// The JA4 of each TLS handshake the site's `host` received from the
/// observation `from` on, in order, without the extensions a resumed
/// handshake adds.
fn handshakes(proving_ground: &ProvingGround, host: &str, from: usize) -> Vec<String> {
    proving_ground.observations().unwrap()["tls_handshakes"]
        .as_array()
        .unwrap()
        .iter()
        .skip(from)
        .filter(|handshake| handshake["sni"] == host)
        .map(|handshake| handshake["ja4_base"].as_str().unwrap().to_owned())
        .collect()
}

/// How many TLS handshakes the site recorded so far.
fn handshakes_so_far(proving_ground: &ProvingGround) -> usize {
    proving_ground.observations().unwrap()["tls_handshakes"]
        .as_array()
        .unwrap()
        .len()
}

/// A crawl of one corpus article on `tier`, robots.txt not read, whose
/// handler reaches `https_url` from its page: through `page.request` on
/// the `http` tier, through `page.goto` on `browser`. Neither trusts the
/// Proving ground's certificate, so each request ends at its handshake,
/// whose `ClientHello` the site still records. Answers the tier of each
/// run of the handler.
fn reach_over_tls(
    engine: &mut Attached,
    proving_ground: &ProvingGround,
    run_id: &str,
    tier: &str,
    https_url: &str,
) -> Vec<Value> {
    let mut settings = settings(proving_ground, tier);
    settings["site_preferences"] = json!({ "respect_robots_txt": false });
    let mut tiers = Vec::new();
    let finished = crawl_declaring(
        engine,
        run_id,
        &[seed(proving_ground, "/corpus/article?n=1", "a")],
        &json!({ "a": {} }),
        &settings,
        &mut |inside, handle| {
            tiers.push(handle["tier"].clone());
            let method = if handle["tier"] == "browser" {
                "page.goto"
            } else {
                "page.request"
            };
            let reached = inside.call(
                method,
                &json!({ "page_id": handle["page_id"], "url": https_url }),
            );
            assert!(reached.get("error").is_some(), "{reached}");
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    tiers
}

/// `fetch.tier: browser_fetch` forces the HTTP tier sent from inside the
/// Session's browser: the handler is given the `browser_fetch` tier,
/// Provenance records it as forced by the Run, and its `page.request` shows the site the browser's TLS `ClientHello`, the
/// one a `browser` run's navigation shows.
///
/// Covers: `story:5-121`, `setting:fetch.tier`, `operation:page.request`
#[test]
fn a_forced_browser_fetch_tier_sends_from_inside_the_sessions_browser() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let https_url = proving_ground
        .url(HOST, "/corpus/article?n=2")
        .replacen("http://", "https://", 1);

    let forced = reach_over_tls(
        &mut engine,
        &proving_ground,
        "forced",
        "browser_fetch",
        &https_url,
    );
    let seen = handshakes_so_far(&proving_ground);
    let browser = reach_over_tls(
        &mut engine,
        &proving_ground,
        "browser",
        "browser",
        &https_url,
    );
    assert!(engine.finished());

    let browsers = handshakes(&proving_ground, HOST, seen);
    let all = handshakes(&proving_ground, HOST, 0);
    let forced_handshakes = &all[..all.len() - browsers.len()];
    assert_eq!(
        (forced, browser),
        (vec![json!("browser_fetch")], vec![json!("browser")])
    );
    // Provenance records the tier that sent each document, forced by the
    // Run (ADR 0023).
    assert_eq!(
        (
            crate::fetch_tiers::tiers(&env, "forced"),
            crate::fetch_tiers::tiers(&env, "browser"),
        ),
        (
            vec![json!(["a", "browser_fetch", "forced", "run", null])],
            vec![json!(["a", "browser", "forced", "run", null])],
        )
    );
    assert!(
        !forced_handshakes.is_empty()
            && !browsers.is_empty()
            && forced_handshakes
                .iter()
                .chain(&browsers)
                .all(|ja4| ja4 == &browsers[0]),
        "browser-fetch {forced_handshakes:?}, the browser {browsers:?}"
    );
}

/// Under `auto`, the Session's `http` run and its `browser` run show the
/// site one TLS `ClientHello`, the browser's, since its HTTP goes through
/// browser-fetch; a Session forced onto `http`, which never moves, shows
/// reqwest's own, another.
///
/// Covers: `story:5-121`
#[test]
fn a_session_that_may_move_shows_one_tls_fingerprint_on_the_http_and_browser_tiers() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let https_url = proving_ground
        .url(HOST, "/corpus/article?n=2")
        .replacen("http://", "https://", 1);

    let moving = reach_over_tls(&mut engine, &proving_ground, "moving", "auto", &https_url);
    let seen = handshakes_so_far(&proving_ground);
    let staying = reach_over_tls(&mut engine, &proving_ground, "staying", "http", &https_url);
    assert!(engine.finished());

    let reqwest = handshakes(&proving_ground, HOST, seen);
    let all = handshakes(&proving_ground, HOST, 0);
    let moving_handshakes = &all[..all.len() - reqwest.len()];
    assert_eq!(
        (moving, staying),
        (vec![json!("http"), json!("browser")], vec![json!("http")])
    );
    assert!(moving_handshakes.len() >= 2, "{moving_handshakes:?}");
    assert!(
        moving_handshakes
            .iter()
            .all(|ja4| ja4 == &moving_handshakes[0]),
        "one fingerprint across the tiers: {moving_handshakes:?}"
    );
    assert!(
        !reqwest.is_empty() && reqwest.iter().all(|ja4| ja4 != &moving_handshakes[0]),
        "reqwest {reqwest:?}, the browser {moving_handshakes:?}"
    );
}

/// The fetch edge pages a late cut breaks off: half the body, then the
/// connection closed 75 ms later, once the browser reads the body as it
/// arrives (#1732). A chunked body and a gzip one, which no length tells
/// cut: a plain body short of its `Content-Length` is the unit tests'.
const LATE_CUTS: [&str; 2] = ["/cut/late/chunked", "/cut/late/gzip-content-length"];

/// How many times each late cut is crawled: the pinned Chromium lost the
/// failure of 4 of 30 such browser-tier crawls before the fix.
const COPIES: usize = 8;

/// The longest the crawl of the late cuts keeps the engine silent: under
/// `fetch.tier: browser_fetch` no handler is asked, so its one message is
/// its end, after each of its 32 loads (about 2 s each with its page).
const LATE_CUTS_CRAWLED: Duration = Duration::from_secs(240);

/// What each request of the Run `run_id` ended as, by URL: its kind, its
/// Error code and its attempts.
fn ended(engine: &mut Attached, run_id: &str) -> BTreeMap<String, Value> {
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
            (
                outcome["request"]["url"].as_str().unwrap().to_owned(),
                json!([
                    outcome["kind"],
                    outcome["error"]["code"],
                    outcome["attempts"]
                ]),
            )
        })
        .collect()
}

/// A body broken off once the browser was reading it, chunked or coded,
/// which no length tells cut, fails each attempt with `response_truncated`
/// on the browser-fetch tier and on the browser tier alike, though the pinned Chromium's interception, which
/// reads the body at its response stage, loses the network's failure of a
/// few such loads (#1732): each is retried once under `crawl.retry.max`,
/// then ends `failed`, never handed to the handler. The site processed
/// each attempt, so none is sent again: it sees two requests for each.
///
/// Covers: `story:5-126`, `setting:crawl.retry.max`, `error:response_truncated`
#[rstest::rstest]
#[case::browser_fetch("browser_fetch")]
#[case::browser("browser")]
fn a_body_cut_once_the_browser_read_it_fails_each_attempt_on_the_browser_tiers(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine_silent_for(&env, LATE_CUTS_CRAWLED);
    let mut settings = settings(&proving_ground, tier);
    settings["site_preferences"] = json!({ "respect_robots_txt": false });
    settings["crawl"] = json!({ "retry": { "max": 1 } });
    settings["politeness"] = json!({ "domain": { "delay": 0 } });
    let targets: Vec<String> = LATE_CUTS
        .iter()
        .flat_map(|path| (1..=COPIES).map(move |copy| format!("{path}?copy={copy}")))
        .collect();
    let seeds: Vec<Value> = targets
        .iter()
        .map(|target| json!({ "url": proving_ground.url("fetch-edge.test", target), "label": "page" }))
        .collect();

    let mut handled = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "late-cuts",
        &seeds,
        &json!({ "page": {} }),
        &settings,
        &mut |_, handle| {
            handled.push(handle["crawl_request"]["url"].clone());
            json!({ "result": {} })
        },
    );
    let ended = ended(&mut engine, "late-cuts");
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(handled, Vec::<Value>::new(), "handed to the handler");
    let otherwise: BTreeMap<&String, &Value> = ended
        .iter()
        .filter(|(_, ended)| **ended != json!(["failed", "response_truncated", 2]))
        .collect();
    assert_eq!(otherwise, BTreeMap::new(), "of {} late cuts", targets.len());
    assert_eq!(ended.len(), targets.len(), "{ended:?}");
    let sent: Vec<(&String, usize)> = targets
        .iter()
        .map(|target| {
            (
                target,
                requests_for(&proving_ground, "fetch-edge.test", target),
            )
        })
        .filter(|(_, sent)| *sent != 2)
        .collect();
    assert_eq!(
        sent,
        Vec::<(&String, usize)>::new(),
        "requests other than two"
    );
}

/// Under `fetch.tier: auto` with `fetch.http_from: browser`, browser-fetch
/// hands a response's head over before reading its body so `crawl.content_types`
/// skips a refused type (`fetch-edge.test/endless/pdf`) promptly with bounded
/// bytes read, while an accepted HTML page's body reaches the handler whole
/// (issue 1632).
///
/// Covers: `story:6-264`, `setting:crawl.content_types`, `setting:fetch.tier`, `setting:fetch.http_from`
#[test]
fn browser_fetch_skips_an_endless_refused_type_before_reading_its_body() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let mut settings = settings(&proving_ground, "auto");
    settings["site_preferences"] = json!({ "respect_robots_txt": false });
    settings["crawl"] = json!({ "retry": { "max": 0 } });
    settings["politeness"] = json!({ "domain": { "delay": 0 } });
    // Cold browser-fetch startup on loaded macOS-x64 runners can take >8 s;
    // keep a bounded navigation timeout while the body-bytes assertion below
    // proves `/endless/pdf` is skipped before reading its body.
    settings["timeout"] = json!({ "navigation": 30_000 });
    let endless_url = proving_ground.url("fetch-edge.test", "/endless/pdf");
    let accepted_url = proving_ground.url(HOST, "/corpus/article?n=1");

    let mut handled: BTreeMap<String, String> = BTreeMap::new();
    let finished = crawl_declaring(
        &mut engine,
        "endless-pdf",
        &[
            json!({ "url": endless_url, "label": "page" }),
            json!({ "url": accepted_url, "label": "page" }),
        ],
        &json!({ "page": {} }),
        &settings,
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            if handle["tier"] == "http" {
                let read = inside.call(
                    "page.formats",
                    &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
                );
                let text = read["result"]["markdown"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                handled.insert(url, text);
            }
            json!({ "result": {} })
        },
    );
    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "endless-pdf" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let by_url: BTreeMap<String, Value> = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {outcomes}"))
        .iter()
        .map(|outcome| {
            (
                outcome["request"]["url"].as_str().unwrap().to_owned(),
                json!([
                    outcome["kind"],
                    outcome["reason"],
                    outcome["error"]["code"],
                    outcome["attempts"],
                ]),
            )
        })
        .collect();
    assert_eq!(
        by_url.get(&endless_url),
        Some(&json!(["skipped", "content_type", null, 1])),
        "{by_url:?}"
    );
    assert_eq!(
        by_url.get(&accepted_url),
        Some(&json!(["succeeded", null, null, 1])),
        "{by_url:?}"
    );
    assert!(
        !handled.contains_key(&endless_url),
        "endless PDF must never reach the handler"
    );
    let accepted_text = handled
        .get(&accepted_url)
        .expect("accepted HTML page reached the http handler");
    assert!(
        !accepted_text.is_empty(),
        "accepted HTML page body reached the handler whole"
    );
    let sent_bytes: Vec<u64> = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| {
            request.host.starts_with("fetch-edge.test") && request.target == "/endless/pdf"
        })
        .filter_map(|request| {
            request
                .delivery
                .as_ref()
                .and_then(|delivery| delivery["body_sent"].as_u64())
        })
        .collect();
    assert!(
        sent_bytes.iter().all(|&bytes| bytes < 16 * 1024 * 1024),
        "endless PDF body bytes sent must be bounded, got {sent_bytes:?}"
    );
}

/// On the `browser` tier, when Foxhound's document reader supplies a sniffed
/// UTF-8 charset at the interception (#1783, D13):
/// - a plain `Content-Length` document cut before its length fails with
///   `response_truncated` without sending a second GET;
/// - a chunked or content-coded cut document is told cut by a single second
///   GET, failing `response_truncated`;
/// - whole charset-sniffed documents reach the handler with UTF-8 decoded
///   (`café`), with 0 extra GETs on plain `Content-Length` and 1 on chunked or
///   gzip;
/// - documents outside the charset path (declaring `charset=utf-8`, cut or
///   whole) send no second GET; and
/// - every second GET charges `requests` through `ledger::charging`.
///
/// Covers: `story:5-126`, `error:response_truncated`
#[test]
fn a_charset_sniffed_late_cut_fails_on_the_browser_tier() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine_silent_for(&env, LATE_CUTS_CRAWLED);
    let mut settings = settings(&proving_ground, "browser");
    settings["site_preferences"] = json!({ "respect_robots_txt": false });
    settings["crawl"] = json!({ "retry": { "max": 0 } });
    settings["politeness"] = json!({ "domain": { "delay": 0 } });

    let cases: [(&str, bool, usize); 8] = [
        ("/cut/late/charset/content-length", false, 1),
        ("/cut/late/charset/chunked", false, 2),
        ("/cut/late/charset/gzip-content-length", false, 2),
        ("/charset/content-length", true, 1),
        ("/charset/chunked", true, 2),
        ("/charset/gzip-content-length", true, 2),
        ("/cut/late/chunked", false, 1),
        ("/target", true, 1),
    ];
    let seeds: Vec<Value> = cases
        .iter()
        .map(|(path, _, _)| {
            json!({ "url": proving_ground.url("fetch-edge.test", path), "label": "page" })
        })
        .collect();

    let mut texts = BTreeMap::new();
    let finished = crawl_declaring(
        &mut engine,
        "charset-late-cuts",
        &seeds,
        &json!({ "page": {} }),
        &settings,
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let read = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
            );
            texts.insert(
                url,
                read["result"]["markdown"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            json!({ "result": {} })
        },
    );
    let outcomes = ended(&mut engine, "charset-late-cuts");
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    for (path, succeeds, expected_gets) in cases {
        let url = proving_ground.url("fetch-edge.test", path);
        let expected_outcome = if succeeds {
            json!(["succeeded", null, 1])
        } else {
            json!(["failed", "response_truncated", 1])
        };
        assert_eq!(
            outcomes.get(&url),
            Some(&expected_outcome),
            "{path}: {outcomes:?}"
        );
        if succeeds && path.starts_with("/charset/") {
            let text = texts.get(&url).expect("whole charset page reached handler");
            assert!(text.contains("café"), "{path} should decode UTF-8: {text}");
        } else if !succeeds {
            assert!(
                !texts.contains_key(&url),
                "cut {path} must not reach handler"
            );
        }
        assert_eq!(
            requests_for(&proving_ground, "fetch-edge.test", path),
            expected_gets,
            "{path}: expected {expected_gets} GET(s)"
        );
    }
    // 8 crawl navigations + 4 charset verification GETs (chunked & gzip, cut & whole).
    assert_eq!(
        finished["result"]["usage"]["requests"],
        json!(12),
        "charset verification GETs must charge usage through ledger::charging: {finished}"
    );
}

/// Minimal local HTTP/1.1 test server for real-Chromium browser-fetch edge cases
/// (`204 No Content`, `304 Not Modified`, and cut `Content-Length` responses).
struct EdgeHttpSite {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

const CUT_PARTIAL_BODY: &[u8] =
    b"partial-browser-fetch-body-0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";

impl EdgeHttpSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                thread::spawn(move || {
                    let mut buf = [0_u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    match path {
                        "/status/204" => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                        }
                        "/status/304" => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
                            );
                        }
                        "/cut/content-length" => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n",
                            );
                            let _ = stream.write_all(CUT_PARTIAL_BODY);
                        }
                        _ => {
                            let body = b"<html><body><main>ok</main></body></html>";
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(body);
                        }
                    }
                    let _ = stream.flush();
                });
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for EdgeHttpSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Real-Chromium regression test (#4467): continuing a `204 No Content` or
/// uncached `304 Not Modified` via `Fetch.continueResponse` aborts the
/// non-committing navigation with `net::ERR_ABORTED`. Both `PendingBody`
/// (`browser_fetch` crawl tier) and `Load` (`page.request`) must treat
/// `NetError::Aborted` on bodiless responses as `Body::Whole(Vec::new())`
/// rather than `response_truncated`.
#[test]
fn browser_fetch_accepts_bodiless_204_and_304_on_crawl_and_page_request() {
    let env = TestEnv::new();
    let site = EdgeHttpSite::start();
    let mut engine = engine(&env);
    let url_204 = site.url("/status/204");
    let url_304 = site.url("/status/304");
    let url_ok = site.url("/ok");

    // 1. PendingBody path: crawl 204 and 304 on `browser_fetch` tier
    // (`consent.handling: off` skips the one-shot browser-tier consent probe).
    let crawl_settings = json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "fetch": { "tier": "browser_fetch" },
        "consent": { "handling": "off" },
        "session": { "pool": { "max_size": 1 } },
        "site_preferences": { "respect_robots_txt": false },
        "crawl": { "retry": { "max": 0 }, "handle_statuses": [304] },
        "politeness": { "domain": { "delay": 0 } },
    });
    let finished = crawl_declaring(
        &mut engine,
        "bodiless-crawl",
        &[
            json!({ "url": url_204, "label": "page" }),
            json!({ "url": url_304, "label": "page" }),
        ],
        &json!({ "page": {} }),
        &crawl_settings,
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let crawl_outcomes = ended(&mut engine, "bodiless-crawl");

    // 2. Load path: `page.request` + `response.body` for 204 and 304 from a browser page.
    let browser_settings = json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "fetch": { "tier": "browser" },
        "session": { "pool": { "max_size": 1 } },
        "site_preferences": { "respect_robots_txt": false },
        "crawl": { "retry": { "max": 0 } },
        "politeness": { "domain": { "delay": 0 } },
    });
    let mut page_req_results: BTreeMap<u64, Value> = BTreeMap::new();
    let finished_browser = crawl_declaring(
        &mut engine,
        "bodiless-page-request",
        &[json!({ "url": url_ok, "label": "page" })],
        &json!({ "page": {} }),
        &browser_settings,
        &mut |inside, handle| {
            for (expected_status, target_url) in [(204_u64, &url_204), (304_u64, &url_304)] {
                let req = inside.call(
                    "page.request",
                    &json!({ "page_id": handle["page_id"], "url": target_url }),
                );
                assert_eq!(
                    req["result"]["status"],
                    json!(expected_status),
                    "page.request {expected_status}: {req}"
                );
                let req_id = req["result"]["request_id"]
                    .as_str()
                    .expect("request_id")
                    .to_owned();
                let body = inside.call(
                    "response.body",
                    &json!({ "page_id": handle["page_id"], "request_id": req_id }),
                );
                page_req_results.insert(expected_status, body);
            }
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_browser["result"]["lifecycle"], "finished",
        "{finished_browser}"
    );
    assert!(engine.finished());

    for url in [&url_204, &url_304] {
        assert_eq!(
            crawl_outcomes.get(url),
            Some(&json!(["succeeded", null, 1])),
            "bodiless crawl {url} must succeed (not response_truncated): {crawl_outcomes:?}"
        );
    }
    for status in [204_u64, 304_u64] {
        let body = page_req_results
            .get(&status)
            .expect("page.request ran for status");
        assert!(
            body.get("error").is_none(),
            "response.body for {status} must not error: {body}"
        );
        assert_eq!(
            body["result"]["size"],
            json!(0),
            "response.body for {status} must be empty: {body}"
        );
    }
}

fn assert_truncated_warc(path: &std::path::Path, expected_partial: &str, label: &str) {
    let text =
        String::from_utf8_lossy(&std::fs::read(path).expect("read recorded WARC")).into_owned();
    assert!(
        text.contains("WARC-Truncated: disconnect"),
        "{label} WARC must mark truncation: {text}"
    );
    assert!(
        text.contains(expected_partial),
        "{label} WARC must record partial body bytes: {text}"
    );
}

/// Real-Chromium regression test (#4467): on a plain `Content-Length` response
/// cut after partial bytes (`net::ERR_CONTENT_LENGTH_MISMATCH`), Chromium 156
/// emits zero `Network.dataReceived` events while `Network.getResponseBody`
/// still holds the partial bytes. Both `Load` (`page.request`) and
/// `PendingBody` (`browser_fetch` crawl tier) must recover the partial bytes so
/// `response_truncated.details.received` is non-zero and `mode: "record"` WARC
/// capture records the truncated partial body.
#[test]
fn browser_fetch_reports_cut_received_bytes_and_records_partial_body() {
    let env = TestEnv::new();
    let site = EdgeHttpSite::start();
    let mut engine = engine(&env);
    let url_cut = site.url("/cut/content-length");
    let url_ok = site.url("/ok");
    let expected_partial = std::str::from_utf8(CUT_PARTIAL_BODY).expect("utf8 partial body");

    // 1. Load path: `page.request` + `response.body` with `mode: "record"`.
    let page_req_warc = env.folder().join("cut-page-request.warc");
    let mut body_result = Value::Null;
    let finished_page = crawl_from(
        &mut engine,
        &json!({
            "run_id": "cut-page-request",
            "seeds": [{ "url": url_ok, "label": "page" }],
            "labels": { "page": {} },
            "recording": { "mode": "record", "path": page_req_warc.to_string_lossy() },
            "settings": {
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 1 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
            },
        }),
        &mut |inside, handle| {
            let req = inside.call(
                "page.request",
                &json!({ "page_id": handle["page_id"], "url": url_cut }),
            );
            assert_eq!(req["result"]["status"], json!(200), "cut head: {req}");
            let req_id = req["result"]["request_id"]
                .as_str()
                .expect("request_id")
                .to_owned();
            body_result = inside.call(
                "response.body",
                &json!({ "page_id": handle["page_id"], "request_id": req_id }),
            );
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_page["result"]["lifecycle"], "finished",
        "{finished_page}"
    );

    // 2. PendingBody path: `browser_fetch` crawl tier with `mode: "record"`.
    let crawl_warc = env.folder().join("cut-crawl.warc");
    let finished_crawl = crawl_from(
        &mut engine,
        &json!({
            "run_id": "cut-crawl",
            "seeds": [{ "url": url_cut, "label": "page" }],
            "labels": { "page": {} },
            "recording": { "mode": "record", "path": crawl_warc.to_string_lossy() },
            "settings": {
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "browser_fetch" },
                "consent": { "handling": "off" },
                "session": { "pool": { "max_size": 1 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
            },
        }),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        finished_crawl["result"]["lifecycle"], "finished",
        "{finished_crawl}"
    );
    let crawl_outcomes = ended(&mut engine, "cut-crawl");
    assert!(engine.finished());

    assert_eq!(
        body_result["error"]["data"]["code"],
        json!("response_truncated"),
        "cut page.request must raise response_truncated: {body_result}"
    );
    assert_eq!(
        body_result["error"]["data"]["received"],
        json!(CUT_PARTIAL_BODY.len()),
        "cut response_truncated must report exact received bytes: {body_result}"
    );
    assert_eq!(
        body_result["error"]["data"]["expected"],
        json!(1000),
        "cut response_truncated must report declared Content-Length: {body_result}"
    );
    assert_truncated_warc(&page_req_warc, expected_partial, "page.request");

    assert_eq!(
        crawl_outcomes.get(&url_cut),
        Some(&json!(["failed", "response_truncated", 1])),
        "cut browser_fetch crawl must fail response_truncated: {crawl_outcomes:?}"
    );
    assert_truncated_warc(&crawl_warc, expected_partial, "browser_fetch crawl");
}

/// Scripted HTTP/1.1 response for real-Chromium charset verification tests
/// (#4914).
#[derive(Clone)]
enum CharsetReply {
    Chunked {
        status: u16,
        body: Vec<u8>,
        cut: bool,
    },
    PlainUtf8 {
        body: Vec<u8>,
    },
    Redirect {
        location: String,
    },
    RateLimit {
        retry_after: String,
    },
    RobotsTxt {
        body: Vec<u8>,
    },
    Stall(Duration),
    /// Sleeps `delay` before sending a chunked `text/html` document with no
    /// `charset=` parameter, so GET #1 finishes after a short `page.goto`
    /// timeout has already expired (#4914).
    DelayedChunked {
        delay: Duration,
        status: u16,
        body: Vec<u8>,
    },
}

fn write_charset_reply(stream: &mut TcpStream, reply: &CharsetReply, stop: &AtomicBool) {
    match reply {
        CharsetReply::Chunked { status, body, cut } => {
            let reason = if *status == 200 { "OK" } else { "Created" };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            let chunk_head = format!("{:x}\r\n", body.len());
            let _ = stream.write_all(chunk_head.as_bytes());
            let _ = stream.write_all(body);
            if !*cut {
                let _ = stream.write_all(b"\r\n0\r\n\r\n");
            }
        }
        CharsetReply::PlainUtf8 { body } => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
        CharsetReply::Redirect { location } => {
            let head = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
        }
        CharsetReply::RateLimit { retry_after } => {
            let body = b"slow down";
            let head = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/plain\r\nRetry-After: {retry_after}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
        CharsetReply::RobotsTxt { body } => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
        CharsetReply::Stall(duration) => {
            let mut waited = Duration::ZERO;
            let poll_interval = Duration::from_millis(50);
            while waited < *duration && !stop.load(Ordering::Acquire) {
                thread::sleep(poll_interval);
                waited += poll_interval;
            }
            return;
        }
        CharsetReply::DelayedChunked {
            delay,
            status,
            body,
        } => {
            let mut waited = Duration::ZERO;
            let poll_interval = Duration::from_millis(25);
            while waited < *delay && !stop.load(Ordering::Acquire) {
                thread::sleep(poll_interval);
                waited += poll_interval;
            }
            if stop.load(Ordering::Acquire) {
                return;
            }
            let reason = match status {
                200 => "OK",
                _ => "Status",
            };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            let chunk_head = format!("{:x}\r\n", body.len());
            let _ = stream.write_all(chunk_head.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.write_all(b"\r\n0\r\n\r\n");
        }
    }
    let _ = stream.flush();
}

/// Loopback HTTP/1.1 fixture serving per-path response sequences and counting
/// exact GETs received per path (#4914).
struct CharsetVerifySite {
    addr: SocketAddr,
    counts: Arc<std::sync::Mutex<BTreeMap<String, usize>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl CharsetVerifySite {
    fn start(routes: BTreeMap<String, Vec<CharsetReply>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let counts = Arc::new(std::sync::Mutex::new(BTreeMap::<String, usize>::new()));
        let counts_loop = Arc::clone(&counts);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let routes = Arc::new(routes);
        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let counts = Arc::clone(&counts_loop);
                let routes = Arc::clone(&routes);
                let stop_conn = Arc::clone(&stop_loop);
                thread::spawn(move || {
                    let mut buf = [0_u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    let hit = {
                        let mut guard = counts.lock().expect("counts lock");
                        let entry = guard.entry(path.clone()).or_insert(0);
                        let current = *entry;
                        *entry += 1;
                        current
                    };
                    if let Some(seq) = routes.get(&path) {
                        let reply = seq
                            .get(hit)
                            .or_else(|| seq.last())
                            .expect("non-empty route replies");
                        write_charset_reply(&mut stream, reply, &stop_conn);
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = stream.flush();
                    }
                });
            }
        });
        Self {
            addr,
            counts,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn url_for_host(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.addr.port())
    }

    fn hits(&self, path: &str) -> usize {
        self.counts
            .lock()
            .expect("counts lock")
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

impl Drop for CharsetVerifySite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Minimal loopback HTTP forward proxy counting forwarded requests and
/// optionally answering a given request ordinal directly with `Proxy-Status`
/// (#4914).
struct CharsetVerifyProxy {
    addr: SocketAddr,
    forwarded: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl CharsetVerifyProxy {
    fn start(origin: SocketAddr, answer_proxy_error_on_hit: Option<usize>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let addr = listener.local_addr().expect("proxy addr");
        let forwarded = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let forwarded_loop = Arc::clone(&forwarded);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while let Ok((mut client, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let forwarded = Arc::clone(&forwarded_loop);
                thread::spawn(move || {
                    let mut buf = [0_u8; 8192];
                    let n = client.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let target = parts.next().unwrap_or("/");
                    let path = target
                        .strip_prefix("http://")
                        .and_then(|rest| rest.find('/').map(|idx| &rest[idx..]))
                        .unwrap_or(target);
                    let hit = forwarded.fetch_add(1, Ordering::SeqCst);
                    if answer_proxy_error_on_hit == Some(hit) {
                        let _ = client.write_all(
                            b"HTTP/1.1 502 Bad Gateway\r\nProxy-Status: test-proxy; error=connection_refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = client.flush();
                        return;
                    }
                    if let Ok(mut upstream) = TcpStream::connect(origin) {
                        let forward_req = format!(
                            "{method} {path} HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = upstream.write_all(forward_req.as_bytes());
                        let _ = upstream.flush();
                        let mut resp = Vec::new();
                        let _ = upstream.read_to_end(&mut resp);
                        let _ = client.write_all(&resp);
                        let _ = client.flush();
                    }
                });
            }
        });
        Self {
            addr,
            forwarded,
            stop,
            thread: Some(thread),
        }
    }

    fn server(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn count(&self) -> usize {
        self.forwarded.load(Ordering::SeqCst)
    }
}

impl Drop for CharsetVerifyProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn outcome_map(engine: &mut Attached, run_id: &str) -> BTreeMap<String, Value> {
    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    outcomes["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {outcomes}"))
        .iter()
        .map(|outcome| {
            (
                outcome["request"]["url"].as_str().unwrap().to_owned(),
                outcome.clone(),
            )
        })
        .collect()
}

/// Real-Chromium verification of `#4914`: on the charset path, the single
/// verification GET accepts the original document only on a complete final URL,
/// status, and decoded-byte match; rejects equal-length changed 200 bodies,
/// status mismatches, final-URL mismatches, and non-HTTP(S) redirects without
/// substituting the verifier, calling a change alone a cut, or making a third
/// verification GET; follows permitted redirects under the same checks; keeps
/// the 429 refusal + `Retry-After` wait and the cut result; and leaves ordinary
/// pages free of verification traffic.
#[test]
fn charset_verification_matches_and_rejects_url_status_body_429_and_cut() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/match".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-same</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-same</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    routes.insert(
        "/equal-len-changed".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-AAAA</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-BBBB</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    routes.insert(
        "/status-mismatch".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-s200</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 201,
                body: "<html><body>café-s200</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    routes.insert(
        "/url-mismatch".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-url1</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Redirect {
                location: "/url-mismatch-other".to_owned(),
            },
        ],
    );
    routes.insert(
        "/url-mismatch-other".to_owned(),
        vec![CharsetReply::Chunked {
            status: 200,
            body: "<html><body>café-url1</body></html>".as_bytes().to_vec(),
            cut: false,
        }],
    );
    routes.insert(
        "/redirect-match".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-loop</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Redirect {
                location: "/redirect-bounce".to_owned(),
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-loop</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    routes.insert(
        "/redirect-bounce".to_owned(),
        vec![CharsetReply::Redirect {
            location: "/redirect-match".to_owned(),
        }],
    );
    routes.insert(
        "/redirect-file".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-file</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Redirect {
                location: "file:///etc/passwd".to_owned(),
            },
        ],
    );
    routes.insert(
        "/verify-cut".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-vcut</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-vcut".as_bytes().to_vec(),
                cut: true,
            },
        ],
    );
    routes.insert(
        "/ordinary".to_owned(),
        vec![CharsetReply::PlainUtf8 {
            body: b"<html><body>ordinary-utf8</body></html>".to_vec(),
        }],
    );
    let site = CharsetVerifySite::start(routes);

    let mut routes_429 = BTreeMap::new();
    routes_429.insert(
        "/verify-429".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-429</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::RateLimit {
                retry_after: "120".to_owned(),
            },
        ],
    );
    routes_429.insert(
        "/after-429".to_owned(),
        vec![CharsetReply::PlainUtf8 {
            body: b"<html><body>after-429</body></html>".to_vec(),
        }],
    );
    let site_429 = CharsetVerifySite::start(routes_429);

    let mut engine = engine_silent_for(&env, Duration::from_secs(120));
    let warc_path = env.folder().join("charset-verify.warc");
    let crawl_settings = json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "fetch": { "tier": "browser" },
        "session": { "pool": { "max_size": 1 } },
        "site_preferences": { "respect_robots_txt": false },
        "crawl": { "retry": { "max": 0 } },
        "politeness": { "domain": { "delay": 0 } },
    });

    let url_match = site.url("/match");
    let url_equal_len = site.url("/equal-len-changed");
    let url_status = site.url("/status-mismatch");
    let url_mismatch = site.url("/url-mismatch");
    let url_redirect_match = site.url("/redirect-match");
    let url_redirect_file = site.url("/redirect-file");
    let url_cut = site.url("/verify-cut");
    let url_ordinary = site.url("/ordinary");

    let mut texts = BTreeMap::new();
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": "charset-verify-main",
            "seeds": [
                { "url": url_match, "label": "page" },
                { "url": url_equal_len, "label": "page" },
                { "url": url_status, "label": "page" },
                { "url": url_mismatch, "label": "page" },
                { "url": url_redirect_match, "label": "page" },
                { "url": url_redirect_file, "label": "page" },
                { "url": url_cut, "label": "page" },
                { "url": url_ordinary, "label": "page" },
            ],
            "labels": { "page": {} },
            "recording": { "mode": "record", "path": warc_path.to_string_lossy() },
            "settings": crawl_settings,
        }),
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let read = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
            );
            texts.insert(
                url,
                read["result"]["markdown"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let outcomes = outcome_map(&mut engine, "charset-verify-main");

    // 2. Separate crawl proving 429 refusal + Retry-After wait enforced by Politeness.
    let url_429 = site_429.url("/verify-429");
    let url_after_429 = site_429.url("/after-429");
    let mut handled_429 = Vec::new();
    let finished_429 = crawl_declaring(
        &mut engine,
        "charset-verify-429",
        &[
            json!({ "url": url_429, "label": "page" }),
            json!({ "url": url_after_429, "label": "page" }),
        ],
        &json!({ "page": {} }),
        &json!({
            "egress": { "private_ranges": ["127.0.0.1/32"] },
            "fetch": { "tier": "browser" },
            "session": { "pool": { "max_size": 1 } },
            "site_preferences": { "respect_robots_txt": false },
            "crawl": { "retry": { "max": 0 } },
            "politeness": {
                "domain": { "delay": 0, "concurrency": 1 },
                "retry_after": { "max": 5_000 },
            },
        }),
        &mut |_, handle| {
            handled_429.push(handle["crawl_request"]["url"].as_str().unwrap().to_owned());
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_429["result"]["lifecycle"], "finished",
        "{finished_429}"
    );
    let outcomes_429 = outcome_map(&mut engine, "charset-verify-429");
    assert!(engine.finished());

    // Match & redirect-match & ordinary succeed with original content.
    assert_eq!(outcomes[&url_match]["kind"], json!("succeeded"));
    assert!(texts[&url_match].contains("café-same"));
    assert_eq!(site.hits("/match"), 2);

    assert_eq!(outcomes[&url_redirect_match]["kind"], json!("succeeded"));
    assert!(texts[&url_redirect_match].contains("café-loop"));
    assert_eq!(site.hits("/redirect-match"), 3);
    assert_eq!(site.hits("/redirect-bounce"), 1);

    assert_eq!(outcomes[&url_ordinary]["kind"], json!("succeeded"));
    assert!(texts[&url_ordinary].contains("ordinary-utf8"));
    assert_eq!(site.hits("/ordinary"), 1);

    // Mismatches fail `navigation_failed` (never `response_truncated`), 0 handler calls, no 3rd GET.
    assert_eq!(outcomes[&url_equal_len]["kind"], json!("failed"));
    assert_eq!(
        outcomes[&url_equal_len]["error"]["code"],
        json!("navigation_failed")
    );
    assert_eq!(
        outcomes[&url_equal_len]["error"]["details"]["error"],
        json!("charset_verification_body_mismatch")
    );
    assert!(!texts.contains_key(&url_equal_len));
    assert_eq!(site.hits("/equal-len-changed"), 2);

    assert_eq!(outcomes[&url_status]["kind"], json!("failed"));
    assert_eq!(
        outcomes[&url_status]["error"]["code"],
        json!("navigation_failed")
    );
    assert_eq!(
        outcomes[&url_status]["error"]["details"]["error"],
        json!("charset_verification_status_mismatch")
    );
    assert!(!texts.contains_key(&url_status));
    assert_eq!(site.hits("/status-mismatch"), 2);

    assert_eq!(outcomes[&url_mismatch]["kind"], json!("failed"));
    assert_eq!(
        outcomes[&url_mismatch]["error"]["code"],
        json!("navigation_failed")
    );
    assert_eq!(
        outcomes[&url_mismatch]["error"]["details"]["error"],
        json!("charset_verification_url_mismatch")
    );
    assert!(!texts.contains_key(&url_mismatch));
    assert_eq!(site.hits("/url-mismatch"), 2);
    assert_eq!(site.hits("/url-mismatch-other"), 1);

    // Non-HTTP(S) redirect refused unsent with `egress_refused` -> crawl skips as `domain_policy`.
    assert_eq!(outcomes[&url_redirect_file]["kind"], json!("skipped"));
    assert_eq!(
        outcomes[&url_redirect_file]["reason"],
        json!("domain_policy")
    );
    assert!(!texts.contains_key(&url_redirect_file));
    assert_eq!(site.hits("/redirect-file"), 2);

    // Cut verifier keeps `response_truncated`.
    assert_eq!(outcomes[&url_cut]["kind"], json!("failed"));
    assert_eq!(
        outcomes[&url_cut]["error"]["code"],
        json!("response_truncated")
    );
    assert!(!texts.contains_key(&url_cut));
    assert_eq!(site.hits("/verify-cut"), 2);

    // Usage: 8 crawl navigations + 7 charset verifications (ordinary had 0) = 15.
    assert_eq!(
        finished["result"]["usage"]["requests"],
        json!(15),
        "expected exact 15 charged requests: {finished}"
    );

    // Recording restriction: failed mismatches wrote 0 WARC records, matching page wrote 1 (no duplicate).
    let warc_text =
        String::from_utf8_lossy(&std::fs::read(&warc_path).expect("read WARC")).into_owned();
    assert!(
        !warc_text.contains("café-AAAA") && !warc_text.contains("café-BBBB"),
        "mismatch must not write original or verifier into WARC"
    );
    assert_eq!(
        warc_text.matches("café-same").count(),
        1,
        "verification GET must not duplicate recorded WARC response"
    );

    // 429 verification keeps refusal + Retry-After and holds subsequent seed unsent.
    assert!(handled_429.is_empty(), "429 must not reach handler");
    assert_eq!(site_429.hits("/verify-429"), 2);
    assert_eq!(
        outcomes_429[&url_429]["kind"],
        json!("blocked"),
        "429 verification must keep blocked outcome: {:?}",
        outcomes_429[&url_429]
    );
    assert_eq!(
        outcomes_429[&url_429]["cause"],
        json!("rate_limit"),
        "429 verification must preserve rate_limit cause: {:?}",
        outcomes_429[&url_429]
    );
    assert_eq!(
        site_429.hits("/after-429"),
        0,
        "Politeness must hold /after-429 unsent after verification 429 Retry-After"
    );
    assert_eq!(
        outcomes_429[&url_after_429]["error"]["code"],
        json!("response_unavailable"),
        "held seed after 429 Retry-After must end unsent with response_unavailable: {:?}",
        outcomes_429[&url_after_429]
    );
}

/// Real-Chromium verification of `#4914` policy enforcement:
/// - `robots.txt` is reapplied on verification redirect hops (`site_preferences_refused`, 0 hits on disallowed URL);
/// - `limits.requests: 1` denies verification before sending (0 unauthorized origin hits, Usage = 1);
/// - proxied verification succeeds with exact origin + proxy counts, and a proxy-answered `Proxy-Status` error surfaces as `proxy_unavailable`.
#[test]
fn charset_verification_enforces_robots_limits_and_proxy() {
    let env = TestEnv::new();

    let mut policy_routes = BTreeMap::new();
    policy_routes.insert(
        "/robots.txt".to_owned(),
        vec![CharsetReply::RobotsTxt {
            body: b"User-agent: *\nDisallow: /secret\n".to_vec(),
        }],
    );
    policy_routes.insert(
        "/robots-hop".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-rob</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Redirect {
                location: "/secret".to_owned(),
            },
        ],
    );
    policy_routes.insert(
        "/secret".to_owned(),
        vec![CharsetReply::Chunked {
            status: 200,
            body: "<html><body>café-rob</body></html>".as_bytes().to_vec(),
            cut: false,
        }],
    );
    policy_routes.insert(
        "/limit-hit".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-lim</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-lim</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    let policy_site = CharsetVerifySite::start(policy_routes);

    let mut proxy_ok_routes = BTreeMap::new();
    proxy_ok_routes.insert(
        "/proxied-match".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-pxy</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-pxy</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    let proxy_ok_site = CharsetVerifySite::start(proxy_ok_routes);
    let proxy_ok = CharsetVerifyProxy::start(proxy_ok_site.addr, None);

    let mut proxy_err_routes = BTreeMap::new();
    proxy_err_routes.insert(
        "/proxied-fail".to_owned(),
        vec![CharsetReply::Chunked {
            status: 200,
            body: "<html><body>café-perr</body></html>".as_bytes().to_vec(),
            cut: false,
        }],
    );
    let proxy_err_site = CharsetVerifySite::start(proxy_err_routes);
    // Hit 0 forwards the original document; hit 1 (verification GET) returns a proxy-answered 502 with Proxy-Status.
    let proxy_err = CharsetVerifyProxy::start(proxy_err_site.addr, Some(1));

    let mut engine = engine_silent_for(&env, Duration::from_secs(120));

    // 1. Robots.txt disallows verification redirect target `/secret` -> 0 hits on `/secret`.
    let url_robots = policy_site.url("/robots-hop");
    let finished_robots = crawl_declaring(
        &mut engine,
        "charset-verify-robots",
        &[json!({ "url": url_robots, "label": "page" })],
        &json!({ "page": {} }),
        &json!({
            "egress": { "private_ranges": ["127.0.0.1/32"] },
            "fetch": { "tier": "browser" },
            "session": { "pool": { "max_size": 1 } },
            "site_preferences": { "respect_robots_txt": true },
            "crawl": { "retry": { "max": 0 } },
            "politeness": { "domain": { "delay": 0 } },
        }),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        finished_robots["result"]["lifecycle"], "finished",
        "{finished_robots}"
    );
    let outcomes_robots = outcome_map(&mut engine, "charset-verify-robots");

    // 2. Request limit (`limits: [{ usage_kind: "requests", amount: 1 }]`) refuses verification BEFORE sending -> 1 hit total.
    let url_limit = policy_site.url("/limit-hit");
    let finished_limit = crawl_from(
        &mut engine,
        &json!({
            "run_id": "charset-verify-limit",
            "seeds": [{ "url": url_limit, "label": "page" }],
            "labels": { "page": {} },
            "limits": [{ "usage_kind": "requests", "amount": 1 }],
            "settings": {
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 1 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
            },
        }),
        &mut |_, _| json!({ "result": {} }),
    );
    let outcomes_limit = outcome_map(&mut engine, "charset-verify-limit");

    // 3. Proxied verification match -> 2 proxy requests, 2 origin hits, Usage = 2.
    let url_proxied_ok = proxy_ok_site.url("/proxied-match");
    let mut proxied_text = String::new();
    let finished_proxy_ok = crawl_declaring(
        &mut engine,
        "charset-verify-proxy-ok",
        &[json!({ "url": url_proxied_ok, "label": "page" })],
        &json!({ "page": {} }),
        &json!({
            "egress": {
                "private_ranges": ["127.0.0.1/32"],
            },
            "proxy": { "server": proxy_ok.server() },
            "fetch": { "tier": "browser" },
            "session": { "pool": { "max_size": 1 } },
            "site_preferences": { "respect_robots_txt": false },
            "crawl": { "retry": { "max": 0 } },
            "politeness": { "domain": { "delay": 0 } },
        }),
        &mut |inside, handle| {
            let read = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
            );
            proxied_text = read["result"]["markdown"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_proxy_ok["result"]["lifecycle"], "finished",
        "{finished_proxy_ok}"
    );
    let outcomes_proxy_ok = outcome_map(&mut engine, "charset-verify-proxy-ok");

    // 4. Proxy-answered verification failure -> `proxy_unavailable`.
    let url_proxied_err = proxy_err_site.url("/proxied-fail");
    let finished_proxy_err = crawl_declaring(
        &mut engine,
        "charset-verify-proxy-err",
        &[json!({ "url": url_proxied_err, "label": "page" })],
        &json!({ "page": {} }),
        &json!({
            "egress": {
                "private_ranges": ["127.0.0.1/32"],
            },
            "proxy": { "server": proxy_err.server() },
            "fetch": { "tier": "browser" },
            "session": { "pool": { "max_size": 1 } },
            "site_preferences": { "respect_robots_txt": false },
            "crawl": { "retry": { "max": 0 } },
            "politeness": { "domain": { "delay": 0 } },
        }),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        finished_proxy_err["result"]["lifecycle"], "finished",
        "{finished_proxy_err}"
    );
    let outcomes_proxy_err = outcome_map(&mut engine, "charset-verify-proxy-err");
    assert!(engine.finished());

    // Robots assertions
    assert_eq!(
        policy_site.hits("/secret"),
        0,
        "robots-disallowed verification redirect must never reach origin"
    );
    assert_eq!(policy_site.hits("/robots-hop"), 2);
    assert_eq!(outcomes_robots[&url_robots]["kind"], json!("skipped"));
    assert_eq!(outcomes_robots[&url_robots]["reason"], json!("robots_txt"));

    // Limit assertions
    assert_eq!(
        policy_site.hits("/limit-hit"),
        1,
        "limits.requests: 1 must stop verification GET before sending"
    );
    assert_eq!(finished_limit["result"]["usage"]["requests"], json!(1));
    assert_eq!(
        outcomes_limit[&url_limit]["error"]["code"],
        json!("limit_reached"),
        "denied request limit must surface as limit_reached: {:?}",
        outcomes_limit[&url_limit]
    );

    // Proxied match assertions
    assert_eq!(
        outcomes_proxy_ok[&url_proxied_ok]["kind"],
        json!("succeeded")
    );
    assert!(proxied_text.contains("café-pxy"));
    assert_eq!(proxy_ok_site.hits("/proxied-match"), 2);
    assert_eq!(proxy_ok.count(), 2);
    assert_eq!(finished_proxy_ok["result"]["usage"]["requests"], json!(2));

    // Proxy-answered failure assertions
    assert_eq!(
        outcomes_proxy_err[&url_proxied_err]["kind"],
        json!("failed")
    );
    assert_eq!(
        outcomes_proxy_err[&url_proxied_err]["error"]["code"],
        json!("proxy_unavailable"),
        "proxy-answered verification must fail proxy_unavailable: {:?}",
        outcomes_proxy_err[&url_proxied_err]
    );
    assert_eq!(proxy_err_site.hits("/proxied-fail"), 1);
    assert_eq!(proxy_err.count(), 2);
}

/// Real-Chromium verification of `#4914` Client `page.goto` error surface,
/// per-call navigation `timeout` on a stalled verifying read, and strict
/// `recording.mode: "replay"` enforcement across verification redirect hops:
/// - direct Client `page.goto` surfaces typed `navigation_failed`
///   (`charset_verification_body_mismatch`) and `response_truncated` errors;
/// - per-call `page.goto` `timeout` expires a stalled verifying read with
///   `deadline_exceeded` naming the call's timeout;
/// - under `recording.mode: "replay"` with loopback `network.resolve`, a
///   verifying read that redirects to an unrecorded non-loopback host fails
///   unsent with `response_not_recorded`.
#[test]
fn charset_verification_client_goto_timeout_and_replay_restrictions() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/seed".to_owned(),
        vec![CharsetReply::PlainUtf8 {
            body: b"<html><body>seed-ok</body></html>".to_vec(),
        }],
    );
    routes.insert(
        "/goto-mismatch".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-G111</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-G222</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    routes.insert(
        "/goto-cut".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-Gcut</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-Gcut".as_bytes().to_vec(),
                cut: true,
            },
        ],
    );
    routes.insert(
        "/goto-stall".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-Gstl</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Stall(Duration::from_secs(10)),
        ],
    );
    routes.insert(
        "/replay-redirect".to_owned(),
        vec![
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-rply</body></html>".as_bytes().to_vec(),
                cut: false,
            },
            CharsetReply::Redirect {
                location: "https://unrecorded-charset.example/target".to_owned(),
            },
        ],
    );
    let site = CharsetVerifySite::start(routes);

    let mut engine = engine_silent_for(&env, Duration::from_secs(120));
    let warc_path = env.folder().join("charset-replay-seed.warc");

    // 1. Direct Client `page.goto` calls on a crawl page surface typed
    //    `navigation_failed`, `response_truncated`, and `deadline_exceeded`
    //    errors; recording the `/seed` crawl also produces a valid WARC for
    //    the replay run below.
    let url_seed = site.url("/seed");
    let url_goto_mismatch = site.url("/goto-mismatch");
    let url_goto_cut = site.url("/goto-cut");
    let url_goto_stall = site.url("/goto-stall");
    let mut goto_mismatch = Value::Null;
    let mut goto_cut = Value::Null;
    let mut goto_stall = Value::Null;
    let mut stall_elapsed = Duration::ZERO;

    let finished_goto = crawl_from(
        &mut engine,
        &json!({
            "run_id": "charset-verify-client-goto",
            "seeds": [{ "url": url_seed, "label": "page" }],
            "labels": { "page": {} },
            "recording": { "mode": "record", "path": warc_path.to_string_lossy() },
            "settings": {
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 1 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
            },
        }),
        &mut |inside, handle| {
            let page_id = handle["page_id"].as_str().expect("browser page_id");
            goto_mismatch = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": url_goto_mismatch }),
            );
            goto_cut = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": url_goto_cut }),
            );
            let started = std::time::Instant::now();
            goto_stall = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": url_goto_stall, "timeout": 1_500 }),
            );
            stall_elapsed = started.elapsed();
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_goto["result"]["lifecycle"], "finished",
        "{finished_goto}"
    );

    // 2. Strict `recording.mode: "replay"` with loopback `network.resolve`
    //    reaches `live-charset.test` live, triggers charset verification, and
    //    refuses the 302 redirect to unrecorded `unrecorded-charset.example`
    //    unsent with `response_not_recorded`.
    let url_replay = site.url_for_host("live-charset.test", "/replay-redirect");
    let mut handled_replay = Vec::new();
    let finished_replay = crawl_from(
        &mut engine,
        &json!({
            "run_id": "charset-verify-replay-redirect",
            "seeds": [{ "url": url_replay, "label": "page" }],
            "labels": { "page": {} },
            "recording": { "mode": "replay", "path": warc_path.to_string_lossy() },
            "settings": {
                "network": { "resolve": { "live-charset.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["live-charset.test", "127.0.0.1/32"] },
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 1 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
            },
        }),
        &mut |_, handle| {
            handled_replay.push(handle["crawl_request"]["url"].as_str().unwrap().to_owned());
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_replay["result"]["lifecycle"], "finished",
        "{finished_replay}"
    );
    let outcomes_replay = outcome_map(&mut engine, "charset-verify-replay-redirect");
    assert!(engine.finished());

    // Direct Client `page.goto` assertions.
    assert_eq!(
        goto_mismatch["error"]["data"]["code"],
        json!("navigation_failed"),
        "direct page.goto mismatch must surface navigation_failed: {goto_mismatch}"
    );
    assert_eq!(
        goto_mismatch["error"]["data"]["error"],
        json!("charset_verification_body_mismatch"),
        "direct page.goto mismatch must carry body mismatch detail: {goto_mismatch}"
    );
    assert_eq!(site.hits("/goto-mismatch"), 2);

    assert_eq!(
        goto_cut["error"]["data"]["code"],
        json!("response_truncated"),
        "direct page.goto cut verifier must surface response_truncated: {goto_cut}"
    );
    assert_eq!(site.hits("/goto-cut"), 2);

    assert_eq!(
        goto_stall["error"]["data"]["code"],
        json!("deadline_exceeded"),
        "per-call page.goto timeout on stalled verifying read must fail deadline_exceeded: {goto_stall}"
    );
    assert_eq!(
        goto_stall["error"]["data"]["limit"]["value"],
        json!(1_500),
        "deadline_exceeded must report the per-call 1500ms timeout: {goto_stall}"
    );
    assert!(
        stall_elapsed < Duration::from_secs(9),
        "per-call 1500ms timeout must abort well before the 10s stall / 30s default (took {stall_elapsed:?})"
    );
    assert_eq!(site.hits("/goto-stall"), 2);

    // Replay redirect restriction assertions.
    assert!(
        handled_replay.is_empty(),
        "replay-refused redirect hop must not deliver original document to handler"
    );
    assert_eq!(site.hits("/replay-redirect"), 2);
    assert_eq!(
        outcomes_replay[&url_replay]["kind"],
        json!("failed"),
        "{:?}",
        outcomes_replay[&url_replay]
    );
    assert_eq!(
        outcomes_replay[&url_replay]["error"]["code"],
        json!("response_not_recorded"),
        "verification redirect to unrecorded host must fail response_not_recorded: {:?}",
        outcomes_replay[&url_replay]
    );
}

/// Real-Chromium verification of `#4914` late-arriving first response after
/// `page.goto` timeout: when GET #1 finishes after `page.goto(..., { timeout })`
/// has already returned `deadline_exceeded`, the Request-stage `NavigationGuard`
/// detects abandonment before verification starts, so zero verification GET #2
/// leaves the browser (`hits == 1`), zero extra Usage is charged, and a
/// subsequent `page.goto` on the same page succeeds cleanly without stale
/// refusal poisoning.
#[test]
fn charset_verification_aborts_late_response_after_goto_timeout() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/seed".to_owned(),
        vec![CharsetReply::PlainUtf8 {
            body: b"<html><body>seed-ok</body></html>".to_vec(),
        }],
    );
    routes.insert(
        "/slow-first".to_owned(),
        vec![
            CharsetReply::DelayedChunked {
                delay: Duration::from_millis(650),
                status: 200,
                body: "<html><body>café-slow-1</body></html>".as_bytes().to_vec(),
            },
            CharsetReply::Chunked {
                status: 200,
                body: "<html><body>café-slow-2</body></html>".as_bytes().to_vec(),
                cut: false,
            },
        ],
    );
    routes.insert(
        "/after-slow".to_owned(),
        vec![CharsetReply::PlainUtf8 {
            body: b"<html><body>after-slow-ok</body></html>".to_vec(),
        }],
    );
    let site = CharsetVerifySite::start(routes);

    let mut engine = engine_silent_for(&env, Duration::from_secs(120));
    let url_seed = site.url("/seed");
    let url_slow = site.url("/slow-first");
    let url_after = site.url("/after-slow");
    let mut goto_slow = Value::Null;
    let mut goto_after = Value::Null;
    let mut hits_after_wait = 0;

    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": "charset-verify-late-first-response",
            "seeds": [{ "url": url_seed, "label": "page" }],
            "labels": { "page": {} },
            "settings": {
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 1 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
            },
        }),
        &mut |inside, handle| {
            let page_id = handle["page_id"].as_str().expect("browser page_id");
            goto_slow = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": url_slow, "timeout": 250 }),
            );
            // Wait long enough for Chromium's in-flight GET #1 (650ms delay) to finish
            // and hit Response-stage interception before issuing the next navigation.
            thread::sleep(Duration::from_millis(900));
            hits_after_wait = site.hits("/slow-first");
            goto_after = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": url_after }),
            );
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert!(engine.finished());

    assert_eq!(
        goto_slow["error"]["data"]["code"],
        json!("deadline_exceeded"),
        "slow GET #1 must time out page.goto with deadline_exceeded: {goto_slow}"
    );
    assert_eq!(
        goto_slow["error"]["data"]["limit"]["value"],
        json!(250),
        "deadline_exceeded must report the 250ms per-call timeout: {goto_slow}"
    );
    assert_eq!(
        hits_after_wait, 1,
        "late GET #1 after page.goto timeout must never trigger verification GET #2"
    );
    assert_eq!(
        site.hits("/slow-first"),
        1,
        "total hits to /slow-first must remain 1 through run finish"
    );
    assert_eq!(
        goto_after["error"],
        Value::Null,
        "subsequent page.goto on the same page must succeed without stale refusal poisoning: {goto_after}"
    );
    assert_eq!(
        goto_after["result"]["response"]["status"],
        json!(200),
        "subsequent page.goto must deliver 200 OK: {goto_after}"
    );
    assert_eq!(site.hits("/after-slow"), 1);
    // Exact Usage: `/seed` (1) + `/slow-first` GET #1 (1) + `/after-slow` (1) = 3.
    // Zero unauthorized verification GET Usage charged.
    assert_eq!(
        finished["result"]["usage"]["requests"],
        json!(3),
        "abandoned late GET #1 must charge zero verification Usage: {finished}"
    );
}
