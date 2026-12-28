//! A crawl's admission through the engine's public interface over the
//! in-memory network (spec #213's Seam 3), on the paused clock: the order
//! the per-domain queues give its work items under each
//! `crawl.domain_order`, and the share of the requests in flight a slow
//! domain holds under it (#2197), the rate cap's spacing and
//! the queues' journal in the Run's file; the backoff and the `Retry-After`
//! a handler met, which hold its domain in the Politeness the Run shares,
//! a `Retry-After` past `politeness.retry_after.max`, which ends the
//! domain's requests `failed` unsent, and one that does not parse, which
//! the Run trace notes (ADR 0118).

use std::collections::BTreeMap;
use std::time::Duration;

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::time::Instant;

use goodfetch_protocol::home::RUN_TRACE_REQUESTS;

use super::{
    RETRY_AFTER, Reply, as_sent, crawl, default_dependencies, dependencies, page_of, run_file,
    run_folder,
};

fn seed(url: &str) -> Value {
    json!({ "url": url, "label": "page" })
}

/// Starts `seeds` under `settings`, finishes the crawl with every attempt
/// answered at once, and answers the URLs in the order their requests came,
/// each with the paused clock's time since the first.
fn handled(env: &TestEnv, seeds: &Value, settings: &Value) -> Vec<(String, Duration)> {
    crawl(
        || dependencies(env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "fair", "seeds": seeds, "settings": settings, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler =
                |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
            client
                .call("run.finish", json!({ "run_id": "fair" }), &mut handler)
                .await;
            let first = client.arrivals.first().map(|(_, at)| *at);
            client
                .arrivals
                .iter()
                .filter(|(message, _)| message["method"] == "crawl_request.handle")
                .map(|(message, at)| {
                    (
                        page_of(&message["params"]),
                        *at - first.expect("a request came"),
                    )
                })
                .collect()
        },
    )
}

fn urls(handled: &[(String, Duration)]) -> Vec<&str> {
    handled.iter().map(|(url, _)| url.as_str()).collect()
}

/// Whether `wait` is a first wait of the backoff's: drawn between 2 s and
/// three times that (ADR 0118).
fn a_first_backoff(wait: Duration) -> bool {
    (Duration::from_secs(2)..=Duration::from_secs(6)).contains(&wait)
}

/// The URLs of the handler requests the engine sent, as they came, each
/// with the paused clock's time since the first.
fn sent(client: &super::Client) -> Vec<(String, Duration)> {
    let first = client.arrivals.first().map(|(_, at)| *at);
    client
        .arrivals
        .iter()
        .filter(|(message, _)| message["method"] == "crawl_request.handle")
        .map(|(message, at)| {
            (
                page_of(&message["params"]),
                *at - first.expect("a request came"),
            )
        })
        .collect()
}

/// One request in flight at a time leaves every domain key with none in
/// flight at each choice, so both orders give the turns.
///
/// `settings` with `crawl.domain_order` at `order`, when one is given.
fn ordered(mut settings: Value, order: Option<&str>) -> Value {
    if let Some(order) = order {
        settings["crawl"]["domain_order"] = json!(order);
    }
    settings
}

/// One handler request: its URL, and when it came and when it was
/// answered, each as the paused clock's time since the first request.
#[derive(Debug, PartialEq, Eq)]
struct Answered {
    url: String,
    came: Duration,
    ended: Duration,
}

/// Starts `seeds` under `settings` and finishes the crawl, answering each
/// handler request once `took` of its URL passed on the paused clock while
/// the others come and are answered meanwhile, as handlers that take that
/// long. Returns the requests, as they came. A handler has the settings'
/// default time, 60 s.
fn answered_after(
    env: &TestEnv,
    seeds: &Value,
    settings: &Value,
    took: impl Fn(&str) -> Duration,
) -> Vec<Answered> {
    crawl(
        || default_dependencies(env, RunStateOptions::default()),
        async |client| {
            let params = json!({ "run_id": "timed", "seeds": seeds, "labels": { "page": {} }, "settings": settings });
            client
                .send(&json!({ "jsonrpc": "2.0", "id": "start", "method": "crawl.start", "params": as_sent("crawl.start", params) }))
                .await;
            // Each request's answer, by when it is due and then by when
            // the request came, with the request's place in `came`.
            let mut due: BTreeMap<(Instant, usize), Value> = BTreeMap::new();
            let mut came: Vec<(String, Instant, Option<Instant>)> = Vec::new();
            loop {
                let next = match due.first_key_value() {
                    Some(((at, _), _)) => tokio::time::timeout_at(*at, client.next()).await,
                    None => Ok(client.next().await),
                };
                let Ok(message) = next else {
                    let Some(((_, index), id)) = due.pop_first() else {
                        continue;
                    };
                    let (_, _, answered) = &mut came[index];
                    *answered = Some(Instant::now());
                    client
                        .send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                        .await;
                    continue;
                };
                let message = message.expect("the engine closed before the crawl finished");
                if message["method"] == "crawl_request.handle" {
                    let url = page_of(&message["params"]);
                    let now = Instant::now();
                    due.insert((now + took(&url), came.len()), message["id"].clone());
                    came.push((url, now, None));
                } else if message["id"] == "start" {
                    client
                        .send(&json!({ "jsonrpc": "2.0", "id": "finish", "method": "run.finish", "params": { "run_id": "timed" } }))
                        .await;
                } else if message["id"] == "finish" {
                    assert_eq!(message["result"]["lifecycle"], "finished", "{message}");
                    break;
                }
            }
            let first = came.first().map(|(_, at, _)| *at).expect("a request came");
            came.into_iter()
                .map(|(url, at, answered)| Answered {
                    url,
                    came: at - first,
                    ended: answered.expect("every request was answered") - first,
                })
                .collect()
        },
    )
}

/// The most requests to `host` in flight at once when one of them came
/// while another host's requests were still to come.
fn most_in_flight_while_others_wait(requests: &[Answered], host: &str) -> usize {
    let of_host = |request: &&Answered| request.url.contains(&format!("://{host}/"));
    let last_other = requests
        .iter()
        .filter(|request| !of_host(request))
        .map(|request| request.came)
        .max()
        .unwrap_or_default();
    requests
        .iter()
        .filter(of_host)
        .filter(|request| request.came < last_other)
        .map(|request| {
            requests
                .iter()
                .filter(of_host)
                .filter(|other| other.came <= request.came && request.came < other.ended)
                .count()
        })
        .max()
        .unwrap_or_default()
}

/// Covers: `story:3-47`, `setting:crawl.domain_order`
#[rstest]
#[case::by_default(None)]
#[case::round_robin(Some("round_robin"))]
fn a_heavy_domain_listed_first_lets_the_small_ones_take_their_turns(#[case] order: Option<&str>) {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://www.heavy.test/2"),
        seed("https://heavy.test/3"),
        seed("https://heavy.test/4"),
        seed("https://a.test/1"),
        seed("https://b.test/1"),
    ]);

    let handled = handled(
        &env,
        &seeds,
        &ordered(
            json!({ "crawl": { "handler": { "concurrency": 1 } } }),
            order,
        ),
    );

    assert_eq!(
        urls(&handled),
        [
            "https://heavy.test/1",
            "https://a.test/1",
            "https://b.test/1",
            "https://www.heavy.test/2",
            "https://heavy.test/3",
            "https://heavy.test/4",
        ]
    );
}

/// Covers: `story:3-49`
#[test]
fn a_seeds_priority_orders_its_domain_and_never_another() {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        { "url": "https://heavy.test/urgent", "label": "page", "priority": 10 },
        seed("https://a.test/1"),
        { "url": "https://a.test/later", "label": "page", "priority": -1 },
        seed("https://a.test/2"),
    ]);

    let handled = handled(
        &env,
        &seeds,
        &json!({ "crawl": { "handler": { "concurrency": 1 } } }),
    );

    assert_eq!(
        urls(&handled),
        [
            "https://heavy.test/urgent",
            "https://a.test/1",
            "https://heavy.test/1",
            "https://a.test/2",
            "https://heavy.test/2",
            "https://a.test/later",
        ]
    );
}

/// Covers: `story:3-51`, `setting:admission.max_requests_per_minute`
#[test]
fn a_rate_cap_spaces_a_crawls_requests_whatever_its_concurrency() {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://a.test/1"),
        seed("https://b.test/1"),
    ]);

    let handled = handled(
        &env,
        &seeds,
        &json!({ "admission": { "max_requests_per_minute": 30 } }),
    );

    assert_eq!(
        handled.iter().map(|(_, at)| *at).collect::<Vec<_>>(),
        [0, 2, 4].map(Duration::from_secs)
    );
}

/// Covers: `story:3-50`
#[test]
fn a_crawls_work_items_are_journaled_with_their_domain_and_its_drained_queues_released() {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://www.heavy.test/1"),
        seed("https://alice.github.io/1"),
    ]);

    handled(&env, &seeds, &json!({}));

    let file = run_file(&env, "fair");
    let keys: Vec<(String, String)> = file
        .prepare("SELECT id, domain_key FROM work_items ORDER BY position")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let domains: i64 = file
        .query_row("SELECT count(*) FROM domains", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        (keys, domains),
        (
            vec![
                ("1".to_owned(), "heavy.test".to_owned()),
                ("2".to_owned(), "alice.github.io".to_owned()),
            ],
            0
        )
    );
}

/// A request whose response's first byte never came backs its domain off:
/// the domain holds no turn for 2 s while the others go, and its retry
/// waits them out (ADRs 0004, 0021 and 0086).
///
/// Covers: `story:3-50`
#[test]
fn a_domain_whose_first_byte_timed_out_backs_off_while_the_others_go() {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        seed("https://a.test/1"),
    ]);
    let mut timed_out = false;

    let handled = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "slow", "seeds": seeds, "settings": { "crawl": { "handler": { "concurrency": 1 } } }, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                if page_of(params) == "https://heavy.test/1" && !timed_out {
                    timed_out = true;
                    return Reply::FailsWith(
                        "deadline_exceeded",
                        true,
                        json!({
                            "limit": { "key": "timeout.first_byte", "value": 30_000, "layer": "default" },
                            "elapsed": 30_000,
                            "waited_for": "first_byte",
                        }),
                    );
                }
                Reply::Records(vec![json!({ "page": page_of(params) })])
            };
            client
                .call("run.finish", json!({ "run_id": "slow" }), &mut handler)
                .await;
            let first = client.arrivals.first().map(|(_, at)| *at);
            client
                .arrivals
                .iter()
                .filter(|(message, _)| message["method"] == "crawl_request.handle")
                .map(|(message, at)| {
                    (
                        page_of(&message["params"]),
                        *at - first.expect("a request came"),
                    )
                })
                .collect::<Vec<_>>()
        },
    );

    assert_eq!(
        urls(&handled),
        [
            "https://heavy.test/1",
            "https://a.test/1",
            "https://heavy.test/1",
            "https://heavy.test/2"
        ]
    );
    assert_eq!(handled[1].1, Duration::ZERO);
    assert!(a_first_backoff(handled[2].1), "{handled:?}");
    assert_eq!(handled[3].1, handled[2].1);
}

/// A handler that met the site's 429, failing with `blocked` for a
/// `rate_limit`, backs its domain off in the Politeness every run of the
/// user shares, or in the one the Run keeps to itself in memory (#2171):
/// the domain's next request waits its first backoff, from 2 s to 6 s,
/// while the others go (ADRs 0021, 0053 and 0118).
///
/// Covers: `story:3-80`, `setting:politeness.sharing`
#[rstest::rstest]
fn a_429_a_handler_met_backs_its_domain_off_while_the_others_go(
    #[values("shared", "run")] sharing: &str,
) {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        seed("https://a.test/1"),
    ]);

    let handled = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "refused", "seeds": seeds, "settings": { "crawl": { "handler": { "concurrency": 1 } }, "politeness": { "sharing": sharing } }, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                if page_of(params) == "https://heavy.test/1" {
                    return Reply::Blocked("rate_limit");
                }
                Reply::Records(vec![json!({ "page": page_of(params) })])
            };
            client
                .call("run.finish", json!({ "run_id": "refused" }), &mut handler)
                .await;
            let first = client.arrivals.first().map(|(_, at)| *at);
            client
                .arrivals
                .iter()
                .filter(|(message, _)| message["method"] == "crawl_request.handle")
                .map(|(message, at)| {
                    (
                        page_of(&message["params"]),
                        *at - first.expect("a request came"),
                    )
                })
                .collect::<Vec<_>>()
        },
    );

    assert_eq!(
        urls(&handled),
        [
            "https://heavy.test/1",
            "https://a.test/1",
            "https://heavy.test/2"
        ]
    );
    assert_eq!(handled[1].1, Duration::ZERO);
    assert!(a_first_backoff(handled[2].1), "{handled:?}");
}

/// A crawl's Politeness switched off: no delay, no per-domain limit, no
/// rate, and robots.txt not obeyed, so no Crawl-delay paces it (ADR 0138),
/// beside `more`.
fn politeness_off(more: &Value) -> Value {
    let mut settings = json!({
        "politeness": { "domain": { "delay": 0, "concurrency": null } },
        "site_preferences": { "respect_robots_txt": false },
    });
    if let (Some(settings), Some(more)) = (settings.as_object_mut(), more.as_object()) {
        for (key, value) in more {
            match (settings.get_mut(key), value) {
                (Some(Value::Object(into)), Value::Object(value)) => {
                    into.extend(value.clone());
                }
                _ => {
                    settings.insert(key.clone(), value.clone());
                }
            }
        }
    }
    settings
}

/// A crawl whose Politeness is switched off consults no Politeness store:
/// the per-user Politeness file is never opened, so never made, and every
/// request goes at once (ADR 0138).
#[test]
fn a_crawl_with_politeness_off_never_opens_the_politeness_file() {
    let env = TestEnv::new();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        seed("https://a.test/1"),
    ]);

    let handled = handled(
        &env,
        &seeds,
        &politeness_off(&json!({ "crawl": { "handler": { "concurrency": 1 } } })),
    );

    assert_eq!(
        (
            urls(&handled).len(),
            env.home().join("politeness.sqlite").exists()
        ),
        (3, false)
    );
}

/// The handler requests sent to `heavy.test` after its first, which met
/// the site's 429, by a crawl one request at a time under `settings`, each
/// with the paused clock's time since the first request.
fn after_a_429(env: &TestEnv, run_id: &str, settings: &Value) -> Vec<(String, Duration)> {
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        seed("https://a.test/1"),
    ]);
    let mut settings = settings.clone();
    settings["crawl"] = json!({ "handler": { "concurrency": 1 } });
    let sent = crawl(
        || dependencies(env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": run_id, "seeds": seeds, "settings": settings, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                if page_of(params) == "https://heavy.test/1" {
                    return Reply::Blocked("rate_limit");
                }
                Reply::Records(vec![json!({ "page": page_of(params) })])
            };
            client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            sent(client)
        },
    );
    sent.into_iter()
        .filter(|(url, _)| url == "https://heavy.test/2")
        .collect()
}

/// With Politeness switched off, the backoff stays its own feature: a 429 a
/// handler met still backs its domain off, its first wait drawn between
/// `politeness.backoff.initial` and three times it, and with
/// `politeness.backoff.enabled` off the domain's next request goes at once
/// (ADRs 0118 and 0138).
#[rstest::rstest]
/// Covers: `story:3-80`, `setting:politeness.backoff.initial`
#[case::backoff_on(
    json!({ "politeness": { "backoff": { "initial": 10_000, "max": 60_000 } } }),
    Duration::from_secs(10)..=Duration::from_secs(30),
)]
/// Covers: `setting:politeness.backoff.enabled`
#[case::backoff_off(
    json!({ "politeness": { "backoff": { "enabled": false } } }),
    Duration::ZERO..=Duration::ZERO,
)]
fn with_politeness_off_a_429_backs_its_domain_off_as_the_backoff_says(
    #[case] backoff: Value,
    #[case] waited: std::ops::RangeInclusive<Duration>,
) {
    let env = TestEnv::new();

    let sent = after_a_429(&env, "off", &politeness_off(&backoff));

    assert!(
        sent.len() == 1 && waited.contains(&sent[0].1),
        "{sent:?} not within {waited:?}"
    );
}

/// Crawls `seeds` one request at a time under `settings`, the handler
/// failing `heavy.test/1` once as `failure` says after `took` of the
/// paused clock, then finishes the crawl; answers the requests sent, the
/// Run report and what `run.failed_requests` lists.
fn crawled_with(
    env: &TestEnv,
    run_id: &str,
    (settings, took): (&Value, Duration),
    failure: &(&'static str, bool, Value),
) -> (Vec<(String, Duration)>, Value, Value) {
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        seed("https://a.test/1"),
    ]);
    let mut settings = settings.clone();
    settings["crawl"] = json!({ "handler": { "concurrency": 1 } });
    let mut failed = false;
    crawl(
        || dependencies(env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": run_id, "seeds": seeds, "settings": settings, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                if page_of(params) == "https://heavy.test/1" && !failed {
                    failed = true;
                    let (code, retryable, details) = failure.clone();
                    return Reply::After(
                        took,
                        Box::new(Reply::FailsWith(code, retryable, details)),
                    );
                }
                Reply::Records(vec![json!({ "page": page_of(params) })])
            };
            let report = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            let failed_requests = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": run_id }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (sent(client), report, failed_requests)
        },
    )
}

/// A site's `Retry-After` a handler met with its 429 or its 503 holds the
/// domain until the time the site asked, 30 s, past any first backoff, in
/// the Politeness the user's runs share or in the one the Run keeps to
/// itself in memory (#2171): nothing more is sent to it before then, while
/// the other domains go (ADR 0118).
///
/// Covers: `story:3-159`, `setting:politeness.sharing`
#[rstest::rstest]
#[case::too_many_requests(("blocked", false, json!({ "cause": "rate_limit", "retry_after": "2026-01-05T09:00:30Z" })))]
#[case::unavailable(("response_unavailable", true, json!({ "status": 503, "retry_after": "2026-01-05T09:00:30Z" })))]
fn a_retry_after_a_handler_met_holds_its_domain_until_the_time_the_site_asked(
    #[case] failure: (&'static str, bool, Value),
    #[values("shared", "run")] sharing: &str,
) {
    let env = TestEnv::new();
    let settings = json!({ "politeness": { "sharing": sharing } });

    let (sent, _, _) = crawled_with(&env, "asked", (&settings, Duration::ZERO), &failure);

    let to_heavy: Vec<Duration> = sent
        .iter()
        .filter(|(url, _)| url.starts_with("https://heavy.test/"))
        .map(|(_, at)| *at)
        .collect();
    assert_eq!(to_heavy[0], Duration::ZERO);
    assert!(
        to_heavy[1..]
            .iter()
            .all(|at| *at >= Duration::from_secs(30)),
        "{sent:?}"
    );
    assert!(
        sent.contains(&("https://a.test/1".to_owned(), Duration::ZERO)),
        "{sent:?}"
    );
}

/// With Politeness switched off, a site's `Retry-After` a handler met with
/// its 429 still holds the domain until the time the site asked, 30 s,
/// while the other domains go (ADRs 0118 and 0138).
///
/// Covers: `story:3-159`
#[test]
fn with_politeness_off_a_retry_after_still_holds_its_domain_until_the_time_the_site_asked() {
    let env = TestEnv::new();

    let (sent, _, _) = crawled_with(
        &env,
        "asked-off",
        (&politeness_off(&json!({})), Duration::ZERO),
        &(
            "blocked",
            false,
            json!({ "cause": "rate_limit", "retry_after": "2026-01-05T09:00:30Z" }),
        ),
    );

    let to_heavy: Vec<Duration> = sent
        .iter()
        .filter(|(url, _)| url.starts_with("https://heavy.test/"))
        .map(|(_, at)| *at)
        .collect();
    assert!(
        to_heavy.len() == 2
            && to_heavy[0] == Duration::ZERO
            && to_heavy[1] >= Duration::from_secs(30)
            && sent.contains(&("https://a.test/1".to_owned(), Duration::ZERO)),
        "{sent:?}"
    );
}

/// The data of each note of a `Retry-After` that does not parse in the
/// request log of `run_id`'s Run trace, in order; none when the Run wrote
/// no request log.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the Run's request log once its engine stopped, on no async worker"
)]
fn unparsable_retry_afters(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let log = match std::fs::read_to_string(run_folder(env, run_id).join(RUN_TRACE_REQUESTS)) {
        Ok(log) => log,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("the request log cannot be read: {error}"),
    };
    log.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["event"] == "crawl.retry_after_unparsable")
        .map(|line| line["data"].clone())
        .collect()
}

/// Crawls `heavy.test`'s page at `path`, its `/2` and `a.test/1`, one
/// handler request at a time; answers the handler requests sent, as
/// [`sent`] does, the ID of the request of `path`, and the notes of a
/// `Retry-After` that does not parse.
fn crawled_at(
    env: &TestEnv,
    run_id: &str,
    path: &str,
) -> (Vec<(String, Duration)>, Value, Vec<Value>) {
    let url = format!("https://heavy.test{path}");
    let seeds = json!([
        seed(&url),
        seed("https://heavy.test/2"),
        seed("https://a.test/1")
    ]);
    let mut id = Value::Null;
    let sent = crawl(
        || dependencies(env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({ "run_id": run_id, "seeds": seeds, "settings": { "crawl": { "handler": { "concurrency": 1 }, "handle_statuses": [503] } }, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            id = started["result"]["seeds"][0]["id"].clone();
            let mut handler =
                |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
            client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            sent(client)
        },
    );
    (sent, id, unparsable_retry_afters(env, run_id))
}

/// A `Retry-After` that does not parse, on the 503 of a request's own
/// document or on a redirect's 302, is noted once in the Run trace's
/// request log, naming the request, the URL that answered, its status and
/// the value as the site sent it; it adds no wait, so after the 503 the
/// domain's next request waits only its first backoff (ADR 0118).
///
/// Covers: `story:3-159`
#[rstest]
fn a_retry_after_that_does_not_parse_is_noted_and_adds_no_wait(#[values(503, 302)] status: u16) {
    let env = TestEnv::new();
    let path = format!("{RETRY_AFTER}{status}/soon");

    let (sent, id, notes) = crawled_at(&env, "unparsable", &path);

    assert!(id.is_string(), "{sent:?}");
    assert_eq!(
        notes,
        [json!({
            "crawl_request_id": id,
            "url": format!("https://heavy.test{path}"),
            "status": status,
            "retry_after": "soon",
        })]
    );
    if status == 503 {
        let at = |url: &str| {
            sent.iter()
                .find(|(sent, _)| sent == url)
                .map(|(_, at)| *at)
                .expect("the request was sent")
        };
        let waited = at("https://heavy.test/2")
            .checked_sub(at(&format!("https://heavy.test{path}")))
            .expect("the next page was sent after the 503");
        assert!(a_first_backoff(waited), "{sent:?}");
    }
}

/// A `Retry-After` of `0`, or of a date already past, parses: it adds no
/// wait and the Run trace notes nothing; nor does it note one the engine
/// does not read, on a document's 200 (ADR 0118).
///
/// Covers: `story:3-159`
#[rstest]
#[case::zero_on_a_503(503, "zero")]
#[case::a_past_date_on_a_503(503, "past")]
#[case::zero_on_a_302(302, "zero")]
#[case::a_past_date_on_a_302(302, "past")]
#[case::one_that_does_not_parse_on_a_200(200, "soon")]
fn a_retry_after_that_asks_no_wait_is_not_noted(#[case] status: u16, #[case] form: &str) {
    let env = TestEnv::new();

    let (sent, _, notes) = crawled_at(&env, "no-wait", &format!("{RETRY_AFTER}{status}/{form}"));

    assert!(notes.is_empty() && sent.len() == 3, "{notes:?} {sent:?}");
}

/// A sitemap's fetch follows its redirect as a page's does: a `Retry-After`
/// on its 302 that does not parse is noted once, naming the sitemap's
/// crawl request (ADR 0118).
///
/// Covers: `story:3-159`
#[test]
fn a_sitemap_s_redirect_notes_a_retry_after_that_does_not_parse() {
    let env = TestEnv::new();
    let url = format!("https://heavy.test{RETRY_AFTER}302/soon");
    let seeds = json!([{ "sitemap": url, "rules": [{ "pattern": "**", "label": "page" }] }]);

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "sitemap", "seeds": seeds, "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "sitemap" }),
                    &mut |params| Reply::Records(vec![json!({ "page": page_of(params) })]),
                )
                .await;
        },
    );
    let notes = unparsable_retry_afters(&env, "sitemap");

    assert!(
        matches!(
            notes.as_slice(),
            [note] if note["crawl_request_id"].is_string()
                && note["url"] == url
                && note["status"] == 302
                && note["retry_after"] == "soon"
        ),
        "{notes:?}"
    );
}

/// A site that asks for an hour, past the 15 minutes of
/// `politeness.retry_after.max`, gets nothing more and is not waited for:
/// the request whose 503 asked ends `failed` with no retry spent, the
/// domain's other request ends `failed` unsent with a `null` status, both
/// with `response_unavailable`, the time the site asked and a `fix` naming
/// the setting, the other domains go, and the Run finishes `incomplete`
/// with both listed for `run.retry_failed` (ADR 0118).
///
/// Covers: `story:3-160`, `setting:politeness.retry_after.max`, `error:response_unavailable`, `operation:run.failed_requests`
#[test]
fn a_retry_after_past_the_bound_ends_its_domains_requests_failed_unsent() {
    let env = TestEnv::new();

    let (sent, report, failed_requests) = crawled_with(
        &env,
        "maintenance",
        (&json!({}), Duration::ZERO),
        &(
            "response_unavailable",
            true,
            json!({ "status": 503, "retry_after": "2026-01-05T10:00:00Z" }),
        ),
    );

    let failed: Vec<(Value, Value, Value, Value, bool)> = failed_requests["result"]["requests"]
        .as_array()
        .expect("failed requests are listed")
        .iter()
        .map(|request| {
            let error = &request["error"];
            (
                request["request"]["url"].clone(),
                error["code"].clone(),
                error["details"]["status"].clone(),
                error["details"]["retry_after"].clone(),
                error["details"]["fix"]
                    .as_str()
                    .is_some_and(|fix| fix.contains("politeness.retry_after.max")),
            )
        })
        .collect();
    assert_eq!(
        (
            urls(&sent),
            &report["result"]["completeness"],
            &report["result"]["completeness_reasons"][0]["code"],
            failed
        ),
        (
            vec!["https://heavy.test/1", "https://a.test/1"],
            &json!("incomplete"),
            &json!("response_unavailable"),
            vec![
                (
                    json!("https://heavy.test/1"),
                    json!("response_unavailable"),
                    json!(503),
                    json!("2026-01-05T10:00:00Z"),
                    true
                ),
                (
                    json!("https://heavy.test/2"),
                    json!("response_unavailable"),
                    Value::Null,
                    json!("2026-01-05T10:00:00Z"),
                    true
                ),
            ]
        )
    );
}

/// A site that asks for 2 s, past a bound of 1 s, is judged when it asked,
/// never when its handler's failure arrived: a handler that took 1.5 s to
/// report the 503 still ends its request `failed` with no retry spent, and
/// the domain's other request, admitted once that failure came, ends
/// `failed` unsent, though the site's time is by then within the bound,
/// while the other domains go (ADR 0118).
///
/// Covers: `story:3-160`, `setting:politeness.retry_after.max`, `error:response_unavailable`, `operation:run.failed_requests`
#[test]
fn a_retry_after_past_the_bound_is_judged_when_the_site_asked_however_late_its_failure_comes() {
    let env = TestEnv::new();
    let bound = json!({
        "politeness": {
            "retry_after": { "max": 1_000 },
            "backoff": { "initial": 500, "max": 1_000 },
        },
    });

    let (sent, report, failed_requests) = crawled_with(
        &env,
        "slow-handler",
        (&bound, Duration::from_millis(1_500)),
        &(
            "response_unavailable",
            true,
            json!({ "status": 503, "retry_after": "2026-01-05T09:00:02Z" }),
        ),
    );

    let failed: Vec<(Value, Value)> = failed_requests["result"]["requests"]
        .as_array()
        .expect("failed requests are listed")
        .iter()
        .map(|request| {
            (
                request["request"]["url"].clone(),
                request["error"]["details"]["status"].clone(),
            )
        })
        .collect();
    assert_eq!(
        (urls(&sent), &report["result"]["completeness"], failed),
        (
            vec!["https://heavy.test/1", "https://a.test/1"],
            &json!("incomplete"),
            vec![
                (json!("https://heavy.test/1"), json!(503)),
                (json!("https://heavy.test/2"), Value::Null),
            ]
        )
    );
}

/// A slow domain among fast ones: `slow.test`'s handler takes 10 s and the
/// others' 1 s, with 4 requests in flight at most.
fn a_slow_domain_among_fast_ones() -> (Value, impl Fn(&str) -> Duration) {
    let seeds: Vec<Value> = ["slow.test", "a.test", "b.test", "c.test"]
        .into_iter()
        .flat_map(|host| (1..=4).map(move |page| seed(&format!("https://{host}/{page}"))))
        .collect();
    let took = |url: &str| {
        Duration::from_secs(if url.starts_with("https://slow.test/") {
            10
        } else {
            1
        })
    };
    (Value::Array(seeds), took)
}

/// A slow domain holds no more than its share of the requests in flight
/// while the fast ones have requests waiting, one of four, since a free
/// one goes to the domain with the fewest in flight; at `round_robin` it
/// takes one each turn and comes to hold all four, today's order (#2197).
///
/// Covers: `story:3-47`, `setting:crawl.domain_order`
#[rstest]
#[case::by_default(None, 1)]
#[case::fewest_in_flight(Some("fewest_in_flight"), 1)]
#[case::round_robin(Some("round_robin"), 4)]
fn a_slow_domain_holds_its_share_of_the_requests_in_flight(
    #[case] order: Option<&str>,
    #[case] most: usize,
) {
    let env = TestEnv::new();
    let (seeds, took) = a_slow_domain_among_fast_ones();

    let requests = answered_after(
        &env,
        &seeds,
        &ordered(
            json!({
                "crawl": { "handler": { "concurrency": 4 } },
                "politeness": { "domain": { "concurrency": null, "delay": 0 } },
            }),
            order,
        ),
        took,
    );

    assert_eq!(
        (
            requests.len(),
            most_in_flight_while_others_wait(&requests, "slow.test")
        ),
        (16, most)
    );
}

/// With one request in flight per domain key, a key with one in flight
/// waits for it, so every key a free request goes to has none: both
/// orders send the same requests at the same moments (#2197).
///
/// Covers: `story:3-47`, `setting:crawl.domain_order`, `setting:politeness.domain.concurrency`
#[test]
fn one_request_per_domain_key_in_flight_gives_the_same_order_either_way() {
    let sent = |order: &str| {
        let env = TestEnv::new();
        let (seeds, took) = a_slow_domain_among_fast_ones();
        let settings = json!({
            "crawl": { "handler": { "concurrency": 4 }, "domain_order": order },
            "politeness": { "domain": { "concurrency": 1 } },
        });
        answered_after(&env, &seeds, &settings, took)
    };

    let fewest = sent("fewest_in_flight");

    assert_eq!(
        (
            most_in_flight_while_others_wait(&fewest, "slow.test"),
            fewest
        ),
        (1, sent("round_robin"))
    );
}

/// A syndication seed reads RSS 2.0, RSS 1.0 and Atom 1.0 feeds (at start and
/// through `run.add_seed`), admits each entry's link at depth 0 with no Payload
/// under the first matching rule (`no_rule` and `out_of_scope` counted), and
/// reports unreadable feeds in `sources` with their URL and why while the
/// others go on (ADR 0139, issue 1851).
///
/// Covers: `row:CO-101`
#[test]
fn syndication_seeds_read_all_three_formats_and_report_unreadable_sources() {
    let env = TestEnv::new();
    let (handled, report) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut handled: Vec<(String, String, u64)> = Vec::new();
            let mut on_request = |params: &Value| {
                let req = &params["crawl_request"];
                assert!(req["payload"].is_null(), "feed entry carries no Payload");
                let depth = req["depth"].as_u64().unwrap_or(0);
                handled.push((
                    req["label"].as_str().unwrap().to_owned(),
                    req["url"].as_str().unwrap().to_owned(),
                    depth,
                ));
                Reply::Records(Vec::new())
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "seeds": [
                            {
                                "syndication": "https://shop.test/feeds/rss2.xml",
                                "rules": [
                                    { "pattern": "https://shop.test/articles/*", "label": "article" },
                                    { "pattern": "https://other.test/**", "label": "article" },
                                ],
                            },
                            {
                                "syndication": "https://shop.test/feeds/rss1.xml",
                                "rules": [{ "pattern": "**/articles/*", "label": "article" }],
                            },
                            {
                                "syndication": "https://shop.test/feeds/broken.xml",
                                "rules": [{ "pattern": "**", "label": "article" }],
                            },
                        ],
                        "labels": {
                            "article": {},
                            "author": {},
                        },
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                        },
                    }),
                    &mut on_request,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start: {started}");
            let run_id = started["result"]["run_id"].as_str().unwrap().to_owned();

            // Add an Atom 1.0 feed dynamically through `run.add_seed`.
            let added = client
                .call(
                    "run.add_seed",
                    json!({
                        "run_id": run_id,
                        "seed": {
                            "syndication": "https://shop.test/feeds/atom.xml",
                            "rules": [{ "pattern": "**/authors/*", "label": "author" }],
                        },
                    }),
                    &mut on_request,
                )
                .await;
            assert_eq!(added["result"]["kind"], "added", "run.add_seed: {added}");

            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut on_request)
                .await;
            (handled, finished["result"].clone())
        },
    );

    let mut handled = handled;
    handled.sort();
    assert_eq!(
        handled,
        vec![
            (
                "article".to_owned(),
                "https://shop.test/articles/1".to_owned(),
                0
            ),
            (
                "article".to_owned(),
                "https://shop.test/articles/2".to_owned(),
                0
            ),
            (
                "author".to_owned(),
                "https://shop.test/authors/1".to_owned(),
                0
            ),
        ]
    );
    let sources = report["sources"]
        .as_array()
        .expect("Run report carries `sources`");
    assert_eq!(sources.len(), 4);
    assert_eq!(sources[0]["url"], "https://shop.test/feeds/rss2.xml");
    assert_eq!(sources[0]["read"], 1);
    assert_eq!(sources[0]["added"], 1);
    assert_eq!(sources[0]["not_added"], 2);
    assert_eq!(
        sources[0]["not_added_by_reason"],
        json!([
            { "name": "no_rule", "count": 1 },
            { "name": "out_of_scope", "count": 1 },
        ])
    );
    assert_eq!(sources[1]["url"], "https://shop.test/feeds/rss1.xml");
    assert_eq!(sources[1]["read"], 1);
    assert_eq!(sources[1]["added"], 1);
    assert_eq!(sources[2]["url"], "https://shop.test/feeds/broken.xml");
    assert_eq!(sources[2]["read"], 0);
    assert_eq!(sources[2]["failed"], 1);
    assert_eq!(
        sources[2]["failure"]["url"],
        "https://shop.test/feeds/broken.xml"
    );
    assert_eq!(sources[2]["failure"]["code"], "response_not_ok");
    assert_eq!(sources[3]["url"], "https://shop.test/feeds/atom.xml");
    assert_eq!(sources[3]["read"], 1);
    assert_eq!(sources[3]["added"], 1);
}

/// Code-free crawl (`CrawlDeclaration`, also used by Recipe manifests) accepts
/// `SyndicationSeed` and seeds its entries into the declared Label (issue 1851).
#[test]
fn code_free_declaration_accepts_syndication_seed() {
    let env = TestEnv::new();
    let report = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "seeds": [
                            {
                                "syndication": "https://shop.test/feeds/atom.xml",
                                "rules": [{ "pattern": "**/authors/*", "label": "author" }],
                            },
                        ],
                        "datasets": [],
                        "declaration": {
                            "labels": [
                                { "name": "author", "extract": [] },
                            ],
                            "datasets": [],
                            "seeds": [],
                        },
                        "settings": {
                            "politeness": { "domain": { "delay": 0 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start: {started}");
            let run_id = started["result"]["run_id"].as_str().unwrap().to_owned();
            let finished = client
                .call("run.report", json!({ "run_id": run_id }), &mut |_| {
                    Reply::Silent
                })
                .await;
            finished["result"].clone()
        },
    );
    assert_eq!(report["lifecycle"], "finished");
    assert_eq!(report["requests"]["succeeded"], 1);
    assert_eq!(report["sources"][0]["added"], 1);
}

/// A crawl replaying a Response recording takes no Politeness permit, delay
/// or backoff and never opens or modifies the shared Politeness file (ADR
/// 0105, #239, #1024); missing crawl requests fail with `response_not_recorded`
/// without retry and appear in the Run report's `recording.misses`.
///
/// Covers: `story:6-249`, `story:6-52`, `story:6-53`
#[test]
fn a_replaying_crawl_takes_no_politeness_permit_delay_or_backoff() {
    let env = TestEnv::new();
    let warc = env.folder().join("heavy.warc");
    std::fs::write(
        &warc,
        concat!(
            "WARC/1.1\r\n",
            "WARC-Type: warcinfo\r\n",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000001>\r\n",
            "WARC-Date: 2026-01-05T09:00:00Z\r\n",
            "Content-Type: application/warc-fields\r\n",
            "Content-Length: 23\r\n\r\n",
            "software: goodfetch/0.1\r\n\r\n",
            "WARC/1.1\r\n",
            "WARC-Type: response\r\n",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000002>\r\n",
            "WARC-Date: 2026-01-05T09:00:01Z\r\n",
            "WARC-Target-URI: https://heavy.test/1\r\n",
            "Content-Type: application/http; msgtype=response\r\n",
            "Content-Length: 52\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>1</p>\r\n\r\n",
            "WARC/1.1\r\n",
            "WARC-Type: response\r\n",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000003>\r\n",
            "WARC-Date: 2026-01-05T09:00:02Z\r\n",
            "WARC-Target-URI: https://heavy.test/2\r\n",
            "Content-Type: application/http; msgtype=response\r\n",
            "Content-Length: 52\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>2</p>\r\n\r\n",
        ),
    )
    .unwrap();
    let warc_path = warc.to_string_lossy().into_owned();
    let seeds = json!([
        seed("https://heavy.test/1"),
        seed("https://heavy.test/2"),
        seed("https://heavy.test/missing"),
    ]);
    let settings = json!({
        "crawl": { "handler": { "concurrency": 1 } },
        "politeness": {
            "sharing": "shared",
            "domain": { "delay": 5_000, "concurrency": 1 },
            "backoff": { "initial": 10_000, "max": 60_000 },
        },
    });
    let (sent, finished) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "replay-politeness",
                        "seeds": seeds,
                        "settings": settings,
                        "labels": { "page": {} },
                        "recording": { "mode": "replay", "path": warc_path },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(
                started["result"].is_object(),
                "crawl.start failed: {started}"
            );
            let mut handler = |params: &Value| {
                if page_of(params) == "https://heavy.test/1" {
                    return Reply::Blocked("rate_limit");
                }
                Reply::Records(vec![json!({ "page": page_of(params) })])
            };
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "replay-politeness" }),
                    &mut handler,
                )
                .await;
            (sent(client), finished)
        },
    );

    let second: Vec<Duration> = sent
        .iter()
        .filter(|(url, _)| url == "https://heavy.test/2")
        .map(|(_, at)| *at)
        .collect();
    assert_eq!(
        (second, env.home().join("politeness.sqlite").exists()),
        (vec![Duration::ZERO], false),
        "replayed crawl must bypass shared Politeness, domain delay and backoff: {sent:?}"
    );
    let recording = &finished["result"]["recording"];
    assert_eq!(recording["mode"], json!("replay"), "report: {finished}");
    assert_eq!(recording["responses_used"], json!(2), "report: {finished}");
    assert!(
        recording["misses"]
            .as_array()
            .is_some_and(|misses| misses.contains(&json!("GET https://heavy.test/missing"))),
        "missing crawl request must be listed in report.recording.misses: {finished}"
    );
}

/// Builds a minimal WARC 1.1 response record (with matching Content-Length).
fn warc_response(id: u32, url: &str, status_line: &str, headers: &str, body: &str) -> String {
    let http = format!("HTTP/1.1 {status_line}\r\n{headers}\r\n{body}");
    format!(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-{id:012}>\r\n\
         WARC-Date: 2026-01-05T09:00:{id:02}Z\r\n\
         WARC-Target-URI: {url}\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n\
         {http}\r\n\r\n",
        http.len()
    )
}

/// Writes the WARC 1.1 fixture for
/// [`a_replaying_crawl_reads_robots_txt_sitemaps_and_redirects_at_zero_delay`].
fn write_replay_robots_warc(path: &std::path::Path) {
    let sitemap_xml = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">",
        "<url><loc>https://site.test/redirect</loc></url>",
        "<url><loc>https://site.test/private/secret</loc></url>",
        "</urlset>"
    );
    let warc_text = format!(
        "WARC/1.1\r\n\
         WARC-Type: warcinfo\r\n\
         WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000001>\r\n\
         WARC-Date: 2026-01-05T09:00:00Z\r\n\
         Content-Type: application/warc-fields\r\n\
         Content-Length: 23\r\n\r\n\
         software: goodfetch/0.1\r\n\r\n{}{}{}{}{}",
        warc_response(
            2,
            "https://site.test/robots.txt",
            "200 OK",
            "Content-Type: text/plain\r\n",
            "User-agent: *\nCrawl-delay: 5\nDisallow: /private/\n",
        ),
        warc_response(
            3,
            "https://site.test/sitemap.xml",
            "200 OK",
            "Content-Type: application/xml\r\n",
            sitemap_xml,
        ),
        warc_response(
            4,
            "https://site.test/redirect",
            "302 Found",
            "Location: https://site.test/target\r\nRetry-After: 10\r\n",
            "",
        ),
        warc_response(
            5,
            "https://site.test/target",
            "200 OK",
            "Content-Type: text/html\r\n",
            "<p>target</p>",
        ),
        warc_response(
            6,
            "https://norobots.test/ok",
            "200 OK",
            "Content-Type: text/html\r\n",
            "<p>no robots</p>",
        ),
    );
    std::fs::write(path, warc_text).unwrap();
}

/// Under a Response recording, a crawl reads robots.txt (obeying `Disallow`
/// and ignoring `Crawl-delay` waits), sitemaps, redirects (ignoring
/// `Retry-After` waits) and discovered links from the file at zero Politeness
/// delay and without touching the shared Politeness file; a missing robots.txt
/// reads as no rules and is listed in `recording.misses` (ADRs 0086 and 0105,
/// #1024).
///
/// Covers: `story:6-249`, `story:6-52`, `story:6-53`
#[test]
fn a_replaying_crawl_reads_robots_txt_sitemaps_and_redirects_at_zero_delay() {
    let env = TestEnv::new();
    let warc = env.folder().join("crawl-full.warc");
    write_replay_robots_warc(&warc);
    let warc_path = warc.to_string_lossy().into_owned();
    let seeds = json!([
        {
            "sitemap": "https://site.test/sitemap.xml",
            "rules": [{ "pattern": "**", "label": "page" }],
        },
        seed("https://norobots.test/ok"),
    ]);
    let settings = json!({
        "fetch": { "tier": "http" },
        "politeness": {
            "sharing": "shared",
            "domain": { "delay": 5_000, "concurrency": 1 },
            "backoff": { "initial": 10_000, "max": 60_000 },
        },
        "site_preferences": { "respect_robots_txt": true },
    });
    let (sent, finished, outcomes) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "replay-robots-sitemap",
                        "seeds": seeds,
                        "settings": settings,
                        "labels": { "page": {} },
                        "recording": { "mode": "replay", "path": warc_path },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(
                started["result"].is_object(),
                "crawl.start failed: {started}"
            );
            let mut handler =
                |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "replay-robots-sitemap" }),
                    &mut handler,
                )
                .await;
            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "replay-robots-sitemap" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            (sent(client), finished, outcomes)
        },
    );

    assert_eq!(
        (
            sent.iter().map(|(_, at)| *at).collect::<Vec<_>>(),
            env.home().join("politeness.sqlite").exists(),
        ),
        (vec![Duration::ZERO; sent.len()], false),
        "all replayed requests must run at t=0 without touching politeness.sqlite: {sent:?}"
    );
    let urls: Vec<&str> = sent.iter().map(|(url, _)| url.as_str()).collect();
    assert!(
        urls.contains(&"https://site.test/redirect")
            && urls.contains(&"https://norobots.test/ok")
            && !urls.contains(&"https://site.test/private/secret"),
        "expected redirect and norobots pages handled, private skipped: {urls:?}"
    );
    let items = outcomes["result"]["outcomes"].as_array().unwrap();
    assert!(
        items.iter().any(|item| {
            item["request"]["url"] == json!("https://site.test/private/secret")
                && item["kind"] == json!("skipped")
                && item["reason"] == json!("robots_txt")
        }),
        "disallowed path must end skipped with robots_txt: {outcomes}"
    );
    let misses = finished["result"]["recording"]["misses"]
        .as_array()
        .unwrap();
    assert!(
        misses.contains(&json!("GET https://norobots.test/robots.txt")),
        "missing robots.txt must be listed as a miss while reading as no rules: {finished}"
    );
}

/// `crawl.start` opens replay bytes sent over the wire (`recording_bytes`,
/// ADR 0105) once per Run without reading the engine's disk, supports empty
/// `recording_bytes` for `TestEngine`'s default empty replay, reports
/// `recorded_from`/`recorded_to`/`written_by`/`misses`, and refuses invalid
/// Base64 with `recording_invalid`.
#[test]
fn crawl_start_replays_inline_recording_bytes_and_empty_replay_without_reading_disk() {
    let env = TestEnv::new();
    let warc = concat!(
        "WARC/1.1\r\n",
        "WARC-Type: warcinfo\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000011>\r\n",
        "WARC-Date: 2020-01-05T09:00:00Z\r\n",
        "Content-Type: application/warc-fields\r\n",
        "Content-Length: 23\r\n\r\n",
        "software: goodfetch/0.1\r\n\r\n",
        "WARC/1.1\r\n",
        "WARC-Type: response\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000012>\r\n",
        "WARC-Date: 2020-01-05T09:00:01Z\r\n",
        "WARC-Target-URI: https://inline.test/items?id=1\r\n",
        "Content-Type: application/http; msgtype=response\r\n",
        "Content-Length: 53\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>ok</p>\r\n\r\n",
    );
    let encoded = data_encoding::BASE64.encode(warc.as_bytes());

    let (inline_finished, inline_outcomes, empty_finished, bad_start) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| run_inline_replay_cases(client, &encoded).await,
    );

    let recording = &inline_finished["result"]["recording"];
    assert_eq!(recording["mode"], json!("replay"));
    assert_eq!(recording["file"], json!("/nonexistent/in-memory.warc"));
    assert_eq!(recording["responses_used"], json!(1));
    assert_eq!(recording["recorded_from"], json!("2020-01-05T09:00:01Z"));
    assert_eq!(recording["recorded_to"], json!("2020-01-05T09:00:01Z"));
    assert_eq!(recording["written_by"], json!("goodfetch/0.1"));
    assert!(
        recording["misses"]
            .as_array()
            .is_some_and(|misses| misses.contains(&json!("GET https://inline.test/items?id=2"))),
        "missing URL must appear in recording.misses: {inline_finished}"
    );

    let outcomes = inline_outcomes["result"]["outcomes"].as_array().unwrap();
    let missing_outcome = outcomes
        .iter()
        .find(|item| item["request"]["url"] == json!("https://inline.test/items?id=2"))
        .expect("missing outcome");
    assert_eq!(missing_outcome["kind"], json!("failed"));
    assert_eq!(
        missing_outcome["error"]["code"],
        json!("response_not_recorded")
    );
    assert_eq!(missing_outcome["error"]["details"]["method"], json!("GET"));
    assert_eq!(
        missing_outcome["error"]["details"]["url"],
        json!("https://inline.test/items?id=2")
    );
    assert_eq!(
        missing_outcome["error"]["details"]["nearest"],
        json!(["https://inline.test/items?id=1"])
    );

    assert_eq!(empty_finished["result"]["requests"]["failed"], json!(1));
    assert!(
        empty_finished["result"]["recording"]["misses"]
            .as_array()
            .is_some_and(|misses| misses.contains(&json!("GET https://any-site.test/page"))),
        "empty replay must record miss for any site: {empty_finished}"
    );
    assert_eq!(
        bad_start["error"]["data"]["code"],
        json!("recording_invalid"),
        "invalid Base64 must fail with recording_invalid: {bad_start}"
    );
}

async fn run_inline_replay_cases(
    client: &mut super::Client,
    encoded: &str,
) -> (Value, Value, Value, Value) {
    let started = client
        .call(
            "crawl.start",
            json!({
                "run_id": "replay-inline-bytes",
                "seeds": [
                    seed("https://inline.test/items?id=1"),
                    seed("https://inline.test/items?id=2"),
                ],
                "labels": { "page": {} },
                "recording": { "mode": "replay", "path": "/nonexistent/in-memory.warc" },
                "recording_bytes": encoded,
            }),
            &mut |_| Reply::Silent,
        )
        .await;
    assert!(
        started["result"].is_object(),
        "crawl.start with recording_bytes failed: {started}"
    );
    let mut handler = |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
    let inline_finished = client
        .call(
            "run.finish",
            json!({ "run_id": "replay-inline-bytes" }),
            &mut handler,
        )
        .await;
    let inline_outcomes = client
        .call(
            "run.outcomes",
            json!({ "run_id": "replay-inline-bytes" }),
            &mut |_| Reply::Silent,
        )
        .await;

    let empty_started = client
        .call(
            "crawl.start",
            json!({
                "run_id": "replay-empty-bytes",
                "seeds": [seed("https://any-site.test/page")],
                "labels": { "page": {} },
                "recording": { "mode": "replay", "path": "" },
                "recording_bytes": "",
            }),
            &mut |_| Reply::Silent,
        )
        .await;
    assert!(
        empty_started["result"].is_object(),
        "crawl.start with empty recording_bytes failed: {empty_started}"
    );
    let empty_finished = client
        .call(
            "run.finish",
            json!({ "run_id": "replay-empty-bytes" }),
            &mut handler,
        )
        .await;

    let bad_start = client
        .call(
            "crawl.start",
            json!({
                "run_id": "replay-bad-base64",
                "seeds": [seed("https://inline.test/items/1")],
                "labels": { "page": {} },
                "recording": { "mode": "replay", "path": "broken.warc" },
                "recording_bytes": "!!!not-base64!!!",
            }),
            &mut |_| Reply::Silent,
        )
        .await;

    (inline_finished, inline_outcomes, empty_finished, bad_start)
}

/// A resuming `crawl.start` whose `resume_run` fails (undeclared crawl Hooks on
/// Checkpoint resume) automatically detaches its pre-attached Response
/// recording with no leaked entry left in `Recordings`, while `strict_replay`
/// keeps crawl-Hook refusal (`incompatible_callback`) and per-Label restriction
/// checks strictly inside Foxhound (#5145).
#[test]
fn crawl_start_failed_resume_detaches_recording_and_strict_replay_checks_hooks_and_labels() {
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::RunId;

    const PROBE_RECORDINGS: Operation = Operation {
        name: "test.crawl_probe_recordings",
        description: "Checks whether a Run has a replay or recorder entry attached.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let warc = concat!(
        "WARC/1.1\r\n",
        "WARC-Type: response\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000099>\r\n",
        "WARC-Date: 2026-12-01T00:00:00Z\r\n",
        "WARC-Target-URI: https://strict.test/page\r\n",
        "Content-Type: application/http; msgtype=response\r\n",
        "Content-Length: 53\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>ok</p>\r\n\r\n",
    );
    let warc_file = env.folder().join("strict.warc");
    std::fs::write(&warc_file, warc).unwrap();
    let warc_path = warc_file.display().to_string();
    let out_warc = env
        .folder()
        .join("failed-resume.warc")
        .display()
        .to_string();
    let checkpoint_file = env.folder().join("hooked.sqlite");
    let checkpoint_path = checkpoint_file.display().to_string();

    let probe_contribution =
        Contribution::new("test-crawl-probe-recordings").with_handler(Handler::new(
            &PROBE_RECORDINGS,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let recs = context.engine().recordings();
                Ok::<Value, CallError>(json!({
                    "replaying": recs.is_replaying(&run_id),
                    "recording": recs.recorder(&run_id).is_some(),
                }))
            },
        ));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(crate::start::contribution(
            super::tiers(),
            goodfetch_sink::Sinks::new(),
        ))
        .with(probe_contribution);
    let engine = Engine::new(identity, &composition).unwrap();

    let (
        hook_refused,
        label_refused,
        failed_replay_resume,
        after_failed_replay,
        failed_record_resume,
        after_failed_record,
    ) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. Foxhound strict_replay refuses crawl Hooks in code with incompatible_callback.
            let hook_refused = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "strict-crawl-hook",
                        "seeds": [seed("https://strict.test/page")],
                        "labels": { "page": {} },
                        "hooks": [{ "name": "audit", "stage": "before_request" }],
                        "settings": { "network": { "resolve": {} } },
                        "recording": { "mode": "strict_replay", "path": warc_path },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            // 2. Foxhound strict_replay validates per-Label settings and refuses outbound secrets.
            let label_refused = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "strict-crawl-label",
                        "seeds": [seed("https://strict.test/page")],
                        "labels": {
                            "page": {
                                "settings": {
                                    "secrets": {
                                        "placeholders": {
                                            "tok": {
                                                "reference": "vault:secret/data/app#token",
                                                "domains": ["strict.test"]
                                            }
                                        }
                                    }
                                }
                            }
                        },
                        "settings": { "network": { "resolve": {} } },
                        "recording": { "mode": "strict_replay", "path": warc_path },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            // 3. Create a Checkpoint of a crawl with Hooks in code, then pause it.
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "hooked-ckpt",
                        "seeds": [seed("https://shop.test/page/1")],
                        "labels": { "page": {} },
                        "hooks": [{ "name": "audit", "stage": "before_request" }],
                        "settings": { "crawl": { "keep_alive": true } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let ckpt = client
                .call(
                    "run.checkpoint",
                    json!({ "run_id": "hooked-ckpt", "location": checkpoint_path }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(ckpt["result"].is_object(), "checkpoint failed: {ckpt}");
            let paused = client
                .call("run.pause", json!({ "run_id": "hooked-ckpt" }), &mut |_| {
                    Reply::Silent
                })
                .await;
            assert!(paused["result"].is_object(), "pause failed: {paused}");

            // 4. Resuming from that Checkpoint without redeclaring its Hooks fails reopen_check;
            // pre-attached replay and record entries must both be detached automatically.
            let failed_replay_resume = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "hooked-ckpt",
                        "checkpoint": checkpoint_path,
                        "seeds": [seed("https://shop.test/page/1")],
                        "labels": { "page": {} },
                        "recording": { "mode": "replay", "path": warc_path },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let after_failed_replay = client
                .call(
                    "test.crawl_probe_recordings",
                    json!({ "run_id": "hooked-ckpt" }),
                    &mut |_| Reply::Silent,
                )
                .await;

            let failed_record_resume = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "hooked-ckpt",
                        "checkpoint": checkpoint_path,
                        "seeds": [seed("https://shop.test/page/1")],
                        "labels": { "page": {} },
                        "recording": { "mode": "record", "path": out_warc },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let after_failed_record = client
                .call(
                    "test.crawl_probe_recordings",
                    json!({ "run_id": "hooked-ckpt" }),
                    &mut |_| Reply::Silent,
                )
                .await;

            (
                hook_refused,
                label_refused,
                failed_replay_resume,
                after_failed_replay,
                failed_record_resume,
                after_failed_record,
            )
        },
    )
    .0;

    assert_eq!(
        (
            &hook_refused["error"]["data"]["code"],
            &hook_refused["error"]["data"]["reason"],
        ),
        (
            &json!("replay_not_allowed"),
            &json!("incompatible_callback")
        ),
        "hook refusal: {hook_refused}"
    );
    assert_eq!(
        (
            &label_refused["error"]["data"]["code"],
            &label_refused["error"]["data"]["service"],
        ),
        (&json!("replay_not_allowed"), &json!("secret_provider")),
        "label refusal: {label_refused}"
    );
    assert!(
        failed_replay_resume["error"].is_object(),
        "expected failed replay resume: {failed_replay_resume}"
    );
    assert_eq!(
        after_failed_replay["result"],
        json!({ "replaying": false, "recording": false }),
        "failed replay resume leaked recording: {after_failed_replay}"
    );
    assert!(
        failed_record_resume["error"].is_object(),
        "expected failed record resume: {failed_record_resume}"
    );
    assert_eq!(
        after_failed_record["result"],
        json!({ "replaying": false, "recording": false }),
        "failed record resume leaked recorder: {after_failed_record}"
    );
}

/// An interrupted `crawl.start` resuming with `mode: "record"` commits its
/// pre-attached recorder once the Run is live (binding live `RunState`), keeps
/// the recorder attached until `run.finish`, and writes the output WARC (#5145).
#[test]
fn crawl_start_interrupted_record_resume_commits_recorder_and_writes_warc() {
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::RunId;

    const PROBE_RECORDING: Operation = Operation {
        name: "test.crawl_probe_record_resume",
        description: "Checks whether a resumed crawl Run keeps its recorder attached.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let out_warc = env.folder().join("resumed-record.warc");
    let out_warc_path = out_warc.display().to_string();

    let probe_contribution =
        Contribution::new("test-crawl-probe-record-resume").with_handler(Handler::new(
            &PROBE_RECORDING,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let recs = context.engine().recordings();
                Ok::<Value, CallError>(json!({
                    "replaying": recs.is_replaying(&run_id),
                    "recording": recs.recorder(&run_id).is_some(),
                }))
            },
        ));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(crate::start::contribution(
            super::tiers(),
            goodfetch_sink::Sinks::new(),
        ))
        .with(probe_contribution);
    let engine = Engine::new(identity, &composition).unwrap();

    let (resumed, probed, finished) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let start_params = json!({
                "run_id": "interrupted-record",
                "seeds": [seed("https://shop.test/page/1")],
                "labels": { "page": {} },
                "recording": { "mode": "record", "path": out_warc_path },
                "settings": { "crawl": { "keep_alive": true } },
            });
            let started = client
                .call("crawl.start", start_params.clone(), &mut super::answer_all)
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            let paused = client
                .call(
                    "run.pause",
                    json!({ "run_id": "interrupted-record" }),
                    &mut super::answer_all,
                )
                .await;
            assert!(paused["result"].is_object(), "pause failed: {paused}");

            let resumed = client
                .call("crawl.start", start_params, &mut super::answer_all)
                .await;
            let probed = client
                .call(
                    "test.crawl_probe_record_resume",
                    json!({ "run_id": "interrupted-record" }),
                    &mut super::answer_all,
                )
                .await;
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "interrupted-record" }),
                    &mut super::answer_all,
                )
                .await;
            (resumed, probed, finished)
        },
    )
    .0;

    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "{resumed}"
    );
    assert_eq!(
        probed["result"],
        json!({ "replaying": false, "recording": true }),
        "resumed crawl recorder was not kept attached: {probed}"
    );
    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            &finished["result"]["recording"]["mode"],
            &finished["result"]["recording"]["written_by"],
        ),
        (
            &json!("finished"),
            &json!("record"),
            &json!("Foxhound 1.4.0"),
        ),
        "finish report: {finished}"
    );
    assert!(
        finished["result"]["recording"]["responses_used"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "expected recorded responses in finish report: {finished}"
    );
    assert!(
        out_warc.is_file(),
        "expected WARC written at {}",
        out_warc.display()
    );
}

/// A colliding `crawl.start(checkpoint)` against a live `mode: "record"` Run
/// fails with `run_in_use` and leaves the live Run's recording intact so
/// `run.finish` still writes the live Run's WARC (#5137 B3).
#[test]
fn crawl_start_checkpoint_run_in_use_collision_preserves_live_run_recording() {
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::RunId;

    const PROBE_COLLISION: Operation = Operation {
        name: "test.crawl_probe_b3_record_collision",
        description: "Checks whether a live Run keeps its recorder after a run_in_use collision.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let live_warc = env.folder().join("live-record.warc");
    let live_warc_path = live_warc.display().to_string();
    let clash_warc = env.folder().join("clash-record.warc");
    let clash_warc_path = clash_warc.display().to_string();
    let checkpoint_file = env.folder().join("live-record.sqlite");
    let checkpoint_path = checkpoint_file.display().to_string();

    let probe_contribution =
        Contribution::new("test-crawl-probe-b3-record").with_handler(Handler::new(
            &PROBE_COLLISION,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let recs = context.engine().recordings();
                Ok::<Value, CallError>(json!({
                    "replaying": recs.is_replaying(&run_id),
                    "recording": recs.recorder(&run_id).is_some(),
                }))
            },
        ));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(crate::start::contribution(
            super::tiers(),
            goodfetch_sink::Sinks::new(),
        ))
        .with(probe_contribution);
    let engine = Engine::new(identity, &composition).unwrap();

    let (before_clash, clash, after_clash, finished) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "live-ckpt-record",
                        "seeds": [seed("https://shop.test/page/1")],
                        "labels": { "page": {} },
                        "recording": { "mode": "record", "path": live_warc_path },
                        "settings": { "crawl": { "keep_alive": true } },
                    }),
                    &mut super::answer_all,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            let ckpt = client
                .call(
                    "run.checkpoint",
                    json!({ "run_id": "live-ckpt-record", "location": checkpoint_path }),
                    &mut super::answer_all,
                )
                .await;
            assert!(ckpt["result"].is_object(), "checkpoint failed: {ckpt}");
            let before_clash = client
                .call(
                    "test.crawl_probe_b3_record_collision",
                    json!({ "run_id": "live-ckpt-record" }),
                    &mut super::answer_all,
                )
                .await;
            let clash = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "live-ckpt-record",
                        "checkpoint": checkpoint_path,
                        "seeds": [seed("https://shop.test/page/1")],
                        "labels": { "page": {} },
                        "recording": { "mode": "record", "path": clash_warc_path },
                        "settings": { "crawl": { "keep_alive": true } },
                    }),
                    &mut super::answer_all,
                )
                .await;
            let after_clash = client
                .call(
                    "test.crawl_probe_b3_record_collision",
                    json!({ "run_id": "live-ckpt-record" }),
                    &mut super::answer_all,
                )
                .await;
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "live-ckpt-record" }),
                    &mut super::answer_all,
                )
                .await;
            (before_clash, clash, after_clash, finished)
        },
    )
    .0;

    assert_eq!(
        before_clash["result"],
        json!({ "replaying": false, "recording": true }),
        "live recorder missing before clash: {before_clash}"
    );
    assert_eq!(
        clash["error"]["data"]["code"],
        json!("run_in_use"),
        "expected run_in_use on colliding checkpoint start: {clash}"
    );
    assert_eq!(
        after_clash["result"],
        json!({ "replaying": false, "recording": true }),
        "colliding checkpoint start evicted live Run's recorder: {after_clash}"
    );
    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            &finished["result"]["recording"]["mode"],
        ),
        (&json!("finished"), &json!("record")),
        "live Run lost recording report on finish: {finished}"
    );
    assert!(
        finished["result"]["recording"]["responses_used"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "expected recorded responses on finish: {finished}"
    );
    assert!(
        live_warc.is_file(),
        "expected live WARC written at {}",
        live_warc.display()
    );
    assert!(
        !clash_warc.exists(),
        "colliding start must not write {}",
        clash_warc.display()
    );
}

/// A colliding `crawl.start(checkpoint)` against a live `mode: "strict_replay"`
/// Run fails with `run_in_use` and leaves the live Run's strict replay archive
/// intact through `run.finish` (#5137 B3).
#[test]
fn crawl_start_checkpoint_run_in_use_collision_preserves_live_strict_replay() {
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::RunId;

    const PROBE_STRICT: Operation = Operation {
        name: "test.crawl_probe_b3_strict_collision",
        description: "Checks whether a live Run keeps strict replay after a run_in_use collision.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let warc = concat!(
        "WARC/1.1\r\n",
        "WARC-Type: response\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-0000000000b3>\r\n",
        "WARC-Date: 2026-12-01T00:00:00Z\r\n",
        "WARC-Target-URI: https://strict.test/page\r\n",
        "Content-Type: application/http; msgtype=response\r\n",
        "Content-Length: 53\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>ok</p>\r\n\r\n",
    );
    let warc_file = env.folder().join("strict-live.warc");
    std::fs::write(&warc_file, warc).unwrap();
    let warc_path = warc_file.display().to_string();
    let checkpoint_file = env.folder().join("live-strict.sqlite");
    let checkpoint_path = checkpoint_file.display().to_string();

    let probe_contribution =
        Contribution::new("test-crawl-probe-b3-strict").with_handler(Handler::new(
            &PROBE_STRICT,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let recs = context.engine().recordings();
                Ok::<Value, CallError>(json!({
                    "replaying": recs.is_replaying(&run_id),
                    "strict_replaying": recs.is_strict_replaying(&run_id),
                }))
            },
        ));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(crate::start::contribution(
            super::tiers(),
            goodfetch_sink::Sinks::new(),
        ))
        .with(probe_contribution);
    let engine = Engine::new(identity, &composition).unwrap();

    let (before_clash, clash, after_clash, finished) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "live-ckpt-strict",
                        "seeds": [seed("https://strict.test/page")],
                        "labels": { "page": {} },
                        "recording": { "mode": "strict_replay", "path": warc_path },
                        "settings": { "crawl": { "keep_alive": true }, "network": { "resolve": {} } },
                    }),
                    &mut super::answer_all,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            let ckpt = client
                .call(
                    "run.checkpoint",
                    json!({ "run_id": "live-ckpt-strict", "location": checkpoint_path }),
                    &mut super::answer_all,
                )
                .await;
            assert!(ckpt["result"].is_object(), "checkpoint failed: {ckpt}");
            let before_clash = client
                .call(
                    "test.crawl_probe_b3_strict_collision",
                    json!({ "run_id": "live-ckpt-strict" }),
                    &mut super::answer_all,
                )
                .await;
            let clash = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "live-ckpt-strict",
                        "checkpoint": checkpoint_path,
                        "seeds": [seed("https://strict.test/page")],
                        "labels": { "page": {} },
                        "recording": { "mode": "strict_replay", "path": warc_path },
                        "settings": { "crawl": { "keep_alive": true }, "network": { "resolve": {} } },
                    }),
                    &mut super::answer_all,
                )
                .await;
            let after_clash = client
                .call(
                    "test.crawl_probe_b3_strict_collision",
                    json!({ "run_id": "live-ckpt-strict" }),
                    &mut super::answer_all,
                )
                .await;
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "live-ckpt-strict" }),
                    &mut super::answer_all,
                )
                .await;
            (before_clash, clash, after_clash, finished)
        },
    )
    .0;

    assert_eq!(
        before_clash["result"],
        json!({ "replaying": true, "strict_replaying": true }),
        "live strict replay missing before clash: {before_clash}"
    );
    assert_eq!(
        clash["error"]["data"]["code"],
        json!("run_in_use"),
        "expected run_in_use on colliding checkpoint start: {clash}"
    );
    assert_eq!(
        after_clash["result"],
        json!({ "replaying": true, "strict_replaying": true }),
        "colliding checkpoint start evicted live strict replay: {after_clash}"
    );
    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            &finished["result"]["recording"]["mode"],
        ),
        (&json!("finished"), &json!("strict_replay")),
        "live strict replay lost recording report on finish: {finished}"
    );
}
