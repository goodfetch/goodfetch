//! A Continuous crawl through the engine's public interface over the
//! in-memory network (spec #1836's Seam 1; ADR 0037's RT-12 and RT-46;
//! ADR 0139), on the paused clock: `crawl.continuous` implies
//! `crawl.keep_alive`, revisits each URL by its Label's `revisit.policy`
//! keeping its ID, reports `idle` and `next_due_at`, preserves coverage
//! across failed revisits, persists in the `revisits` table (and works at
//! `run_state.memory.budget: 0`), ends cleanly on `run.finish`, counts idle
//! time toward `timeout.run`, and leaves batch crawls untouched.

#![expect(
    clippy::disallowed_types,
    reason = "in-memory test transport records headers under a plain lock, on no loom path"
)]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Client, Reply, answer_all, crawl, crawl_connected, dependencies, seeds};

mod light_browser;
mod refusals;
mod revalidation;
mod tier_race;

fn seed(url: &str) -> Value {
    json!({ "url": url, "label": "page" })
}

fn every_label(interval_ms: u64) -> Value {
    json!({
        "page": {
            "settings": {
                "revisit": {
                    "policy": { "kind": "every", "interval": interval_ms },
                    "change_check": "none",
                }
            }
        }
    })
}

/// Advances the paused clock so the engine processes due revisits.
async fn advance(duration: Duration) {
    tokio::time::sleep(duration).await;
}

/// Polls `run.progress` until `predicate` holds, answering handler requests
/// along the way.
async fn progress_matching(
    client: &mut Client,
    run_id: &str,
    predicate: impl Fn(&Value) -> bool,
    handler: &mut impl FnMut(&Value) -> Reply,
) -> Value {
    let mut after: Option<Value> = None;
    loop {
        let params = match &after {
            None => json!({ "run_id": run_id }),
            Some(pos) => json!({ "run_id": run_id, "after": pos }),
        };
        let answer = client.call("run.progress", params, handler).await;
        assert!(
            answer["error"].is_null(),
            "run.progress failed while waiting for progress: {answer}"
        );
        let result = answer["result"].clone();
        if predicate(&result) {
            return result;
        }
        after = Some(result["position"].clone());
    }
}

/// A Continuous crawl stays running when its Frontier empties, reports
/// `idle: true` with `next_due_at`, re-admits due URLs keeping the same ID
/// and incrementing attempt numbers (never a `duplicate`), and runs a full
/// month (30 daily revisits) in seconds on the paused clock.
///
/// Covers: `row:RT-12`, `row:RT-46`, `setting:crawl.continuous.enabled`, `setting:revisit.policy`, `operation:run.progress`, `operation:run.finish`
#[test]
fn a_continuous_crawl_revisits_for_a_month_keeping_id_and_reporting_next_due_at() {
    let env = TestEnv::new();
    let seen_ids = std::cell::RefCell::new(Vec::<(String, u64)>::new());
    let mut handler = |params: &Value| {
        let id = params["crawl_request"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let attempt = params["attempt"].as_u64().unwrap_or(0);
        seen_ids.borrow_mut().push((id, attempt));
        Reply::Records(Vec::new())
    };

    let (idle_progress, outcomes, report) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut labels = every_label(86_400_000);
            labels["article"] =
                json!({ "settings": { "revisit": { "policy": { "kind": "never" } } } });
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "month",
                        "seeds": [seed("https://shop.test/daily"), seed("https://shop.test/once")],
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                        "labels": labels,
                    }),
                    &mut handler,
                )
                .await;
            client
                .call(
                    "run.add_seed",
                    json!({
                        "run_id": "month",
                        "seed": { "url": "https://shop.test/article", "label": "article" },
                    }),
                    &mut handler,
                )
                .await;
            let is_idle = |p: &Value| p["idle"] == true && p.get("next_due_at").is_some();
            let idle_progress = progress_matching(client, "month", is_idle, &mut handler).await;
            for _ in 0..30 {
                advance(Duration::from_hours(24)).await;
                let _ = progress_matching(client, "month", is_idle, &mut handler).await;
            }
            let report = client
                .call("run.finish", json!({ "run_id": "month" }), &mut handler)
                .await;
            let outcomes = client
                .call("run.outcomes", json!({ "run_id": "month" }), &mut handler)
                .await;
            (idle_progress, outcomes, report)
        },
    );

    assert_eq!(idle_progress["idle"], true);
    assert!(
        idle_progress["next_due_at"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z')),
        "expected RFC 3339 next_due_at, got: {idle_progress}"
    );
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(report["result"]["completeness"], "complete", "{report}");
    assert_eq!(report["result"]["requests"]["succeeded"], 3, "{report}");
    assert_eq!(report["result"]["requests"]["skipped"], 0, "{report}");

    let recorded = seen_ids.borrow();
    let page_1_attempts: Vec<u64> = recorded
        .iter()
        .filter(|(id, _)| id == "1")
        .map(|(_, a)| *a)
        .collect();
    assert!(page_1_attempts.len() >= 30, "got {page_1_attempts:?}");
    assert_eq!((page_1_attempts[0], page_1_attempts[1]), (1, 2));
    let article_attempts: Vec<u64> = recorded
        .iter()
        .filter(|(id, _)| id == "3")
        .map(|(_, a)| *a)
        .collect();
    assert_eq!(article_attempts, vec![1]);
    assert!(
        outcomes["result"]["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["kind"] != "skipped"),
        "a revisit is never a duplicate"
    );
}

/// `run.finish` schedules no more revisits, finishes first visits still
/// waiting, and ends the Run `finished`; idle time counts toward `timeout.run`.
///
/// Covers: `row:RT-12`, `row:RT-46`, `setting:crawl.continuous.enabled`, `setting:timeout.run`
#[test]
fn a_continuous_crawls_idle_time_counts_toward_run_timeout() {
    let env = TestEnv::new();

    let report = crawl_connected(
        &json!({ "timeout": { "run": 60_000 } }),
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "timed",
                        "seeds": seeds(1),
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": { "policy": { "kind": "every", "interval": 3_600_000 } }
                                }
                            }
                        },
                    }),
                    &mut answer_all,
                )
                .await;
            client
                .call("crawl.serve", json!({ "run_id": "timed" }), &mut answer_all)
                .await
        },
    );

    assert_eq!(report["result"]["lifecycle"], "stopped", "{report}");
    assert_eq!(
        report["result"]["stop_reason"],
        json!({ "kind": "timeout" }),
        "{report}"
    );
    assert_eq!(
        report["result"]["ended_at"],
        json!("2026-01-05T09:01:00Z"),
        "{report}"
    );
}

/// Completeness reads whether each URL has ever been visited: a URL that
/// succeeded on its first visit and failed on a later revisit stays `complete`.
///
/// Covers: `row:RT-46`, `setting:crawl.continuous.enabled`, `setting:revisit.policy`
#[test]
fn a_later_failed_revisit_does_not_take_back_coverage() {
    let env = TestEnv::new();
    let mut calls = 0usize;
    let mut handler = |_: &Value| {
        let n = calls;
        calls += 1;
        if n == 0 {
            Reply::Records(Vec::new())
        } else {
            Reply::Fails("handler_failed", false)
        }
    };

    let report = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "coverage",
                        "seeds": [seed("https://shop.test/item")],
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 10_000 },
                                        "change_check": "none",
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;

            // Wait for first visit to settle and go idle.
            let _ =
                progress_matching(client, "coverage", |p| p["idle"] == true, &mut handler).await;

            // Advance past the 10 s revisit interval so the revisit runs and fails.
            advance(Duration::from_secs(10)).await;
            let _ = progress_matching(
                client,
                "coverage",
                |p| p["requests"]["failed"] == 1,
                &mut handler,
            )
            .await;

            client
                .call("run.finish", json!({ "run_id": "coverage" }), &mut handler)
                .await
        },
    );

    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(
        report["result"]["completeness"], "complete",
        "a URL already visited once stays covered when a later revisit fails: {report}"
    );
    assert_eq!(report["result"]["requests"]["failed"], 1, "{report}");
}

/// A batch crawl accepts `revisit.policy` while `config.explain` marks it
/// inactive (`yields_to` `crawl.continuous = false`), writes 0 rows to
/// `revisits`, and a Continuous crawl at `run_state.memory.budget: 0` reads
/// due windows from `revisits` and `run.discard` removes the run file.
///
/// Covers: `row:RT-46`, `setting:crawl.continuous.enabled`, `setting:revisit.policy`, `operation:config.explain`, `operation:run.discard`
#[test]
fn batch_accepts_revisit_policy_marked_inactive_and_spilled_continuous_uses_revisits_table() {
    let env = TestEnv::new();

    let (explained, spilled_visits, discarded) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["revisit.policy"],
                        "settings": { "revisit": { "policy": { "kind": "every", "interval": 60_000 } } }
                    }),
                    &mut answer_all,
                )
                .await;
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "batch-revisit",
                        "seeds": [seed("https://shop.test/a")],
                        "labels": every_label(1000),
                    }),
                    &mut answer_all,
                )
                .await;
            let batch_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "batch-revisit" }),
                    &mut answer_all,
                )
                .await;
            assert_eq!(batch_report["result"]["lifecycle"], "finished");

            let count = Rc::new(Cell::new(0usize));
            let count_h = Rc::clone(&count);
            let mut count_handler = move |_: &Value| {
                count_h.set(count_h.get() + 1);
                Reply::Records(Vec::new())
            };
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "spilled-cont",
                        "seeds": [seed("https://shop.test/b")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "run_state": { "memory": { "budget": 0 } },
                        },
                        "labels": every_label(5_000),
                    }),
                    &mut count_handler,
                )
                .await;
            let _ = progress_matching(
                client,
                "spilled-cont",
                |p| p["idle"] == true && p.get("next_due_at").is_some(),
                &mut count_handler,
            )
            .await;
            advance(Duration::from_secs(5)).await;
            let _ = progress_matching(
                client,
                "spilled-cont",
                |p| p["idle"] == true && count.get() >= 2,
                &mut count_handler,
            )
            .await;
            let id = json!({ "run_id": "spilled-cont" });
            let finish_spilled = client
                .call("run.finish", id.clone(), &mut count_handler)
                .await;
            assert_eq!(finish_spilled["result"]["lifecycle"], "finished");
            let discarded = client.call("run.discard", id, &mut count_handler).await;
            (explained, count.get(), discarded)
        },
    );

    let setting = &explained["result"]["settings"][0];
    assert_eq!(setting["key"], "revisit.policy");
    assert_eq!(
        setting["yields_to"]["key"], "crawl.continuous.enabled",
        "expected revisit.policy to yield to crawl.continuous on batch crawl: {setting}"
    );
    assert_eq!(setting["yields_to"]["value"], false);
    assert!(
        spilled_visits >= 2,
        "expected spilled revisit to run, got {spilled_visits}"
    );
    assert!(
        discarded.get("error").is_none(),
        "expected discard ok: {discarded}"
    );
}

type RecordedRequest = (String, Vec<(String, String)>);
type SiteResponse = (u16, Vec<(String, String)>, String);
type Responder = Box<dyn Fn(&goodfetch_fetch_tier::Hop) -> SiteResponse + Send + Sync>;

/// Custom in-memory HTTP transport that records request headers and serves
/// scripted responses for conditional GET / 304 / signature tests (#1841).
struct ScriptedSite {
    recorded: std::sync::Mutex<Vec<RecordedRequest>>,
    respond: Responder,
}

impl goodfetch_fetch_tier::Transport for ScriptedSite {
    fn send<'a>(
        &'a self,
        hop: &'a goodfetch_fetch_tier::Hop,
        _reuse: goodfetch_fetch_tier::Reuse,
    ) -> goodfetch_fetch_tier::Sending<'a, goodfetch_fetch_tier::Sent> {
        if hop.url.path() == "/robots.txt" {
            let sent = goodfetch_fetch_tier::Sent {
                status: 404,
                headers: [("content-type", "text/plain")].into_iter().collect(),
                body: Box::new(goodfetch_memory_site::Whole::new("not found")),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                forwarded: false,
                origin: None,
            };
            return Box::pin(std::future::ready(Ok(sent)));
        }
        self.recorded
            .lock()
            .unwrap()
            .push((hop.url.to_string(), hop.headers.as_pairs().to_vec()));
        let (status, headers, body) = (self.respond)(hop);
        let sent = goodfetch_fetch_tier::Sent {
            status,
            headers: headers.into_iter().collect(),
            body: Box::new(goodfetch_memory_site::Whole::new(body)),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            forwarded: false,
            origin: None,
        };
        Box::pin(std::future::ready(Ok(sent)))
    }
}

const HUB: &str = "https://hub.example/push";

type Subscriptions = tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>;

fn site_with_hub(
    respond: impl Fn(&goodfetch_fetch_tier::Hop) -> SiteResponse + Send + Sync + 'static,
) -> (std::sync::Arc<ScriptedSite>, Subscriptions) {
    let (posts, subscriptions) = tokio::sync::mpsc::unbounded_channel();
    let site = ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            if hop.method.as_str() == "POST" {
                posts
                    .send((
                        hop.url.to_string(),
                        hop.body.as_deref().expect("subscription form").to_vec(),
                    ))
                    .unwrap();
                (202, vec![], String::new())
            } else {
                respond(hop)
            }
        }),
    };
    (std::sync::Arc::new(site), subscriptions)
}

fn listener_dependencies(env: &TestEnv) -> goodfetch_engine::Dependencies {
    let deps = dependencies(env, RunStateOptions::default());
    let files = goodfetch_engine::settings::SettingsFiles::of(
        &deps.home,
        &goodfetch_protocol::connection::ProductVersion::parse("1.4.0").unwrap(),
    );
    let mut config = std::fs::read_to_string(files.user_configuration()).unwrap();
    config.push_str("\n[settings.http_listener]\npublic_url = \"https://crawler.example\"\n");
    std::fs::write(files.user_configuration(), config).unwrap();
    deps
}

async fn subscription(
    posts: &mut Subscriptions,
    expected_hub: &str,
) -> std::collections::HashMap<String, String> {
    let (url, post) = tokio::time::timeout(Duration::from_secs(30), posts.recv())
        .await
        .expect("expected the hub to receive a subscription POST")
        .unwrap();
    assert_eq!(url, expected_hub);
    goodfetch_engine::websub::parse_form_urlencoded(&post)
}

fn engine_with_site(site: std::sync::Arc<ScriptedSite>) -> goodfetch_engine::Engine {
    let identity = goodfetch_engine::Identity {
        product: goodfetch_protocol::catalog::Product::Foxhound,
        product_version: goodfetch_protocol::connection::ProductVersion::parse("1.4.0").unwrap(),
        channel: goodfetch_engine::Channel::CratesIo,
    };
    let composition = goodfetch_engine::Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(goodfetch_sink::contribution())
        .with(crate::contribution(
            goodfetch_fetch_tier::FetchTiers::serving(site),
            goodfetch_sink::Sinks::new(),
        ));
    goodfetch_engine::Engine::new(identity, &composition).unwrap()
}

/// A revisit sends stored `If-None-Match` and `If-Modified-Since` validators
/// (independent of the Response cache, even after 40 days); a 304 ends
/// `unchanged` with 0 HTML parses and no handler run, leaving
/// `run.failed_requests` and `run.retry_failed` unchanged; a changed 200
/// runs the handler with 1 single Page analysis parse (ADR 0118, ADR 0139, ADR 0140).
///
/// Covers: `row:CO-31`, `setting:revisit.change_check`, `setting:revisit.on_unchanged`, `operation:run.failed_requests`, `operation:run.retry_failed`
#[test]
fn conditional_get_304_ends_unchanged_with_zero_parses_and_change_runs_handler() {
    let env = TestEnv::new();
    let version = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
    let v_resp = std::sync::Arc::clone(&version);
    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let current = v_resp.load(std::sync::atomic::Ordering::SeqCst);
            let etag = format!("\"v{current}\"");
            let lm = "Mon, 05 Jan 2026 08:00:00 GMT".to_owned();
            let inm = hop.headers.get("if-none-match");
            if inm == Some(etag.as_str()) {
                return (
                    304,
                    vec![("etag".to_owned(), etag), ("last-modified".to_owned(), lm)],
                    String::new(),
                );
            }
            (
                200,
                vec![
                    (
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    ),
                    ("etag".to_owned(), etag),
                    ("last-modified".to_owned(), lm),
                ],
                format!(
                    "<!doctype html><html><body><h1>Version {current}</h1><p>Body {current}</p></body></html>"
                ),
            )
        }),
    });
    let metrics = goodfetch_engine::metrics::Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine_with_site(std::sync::Arc::clone(&site)).with_metrics(metrics);
    let visit_count = Rc::new(Cell::new(0usize));
    let visit_count_h = Rc::clone(&visit_count);
    let mut handler = move |_: &Value| {
        visit_count_h.set(visit_count_h.get() + 1);
        Reply::Records(vec![json!({ "seen": visit_count_h.get() })])
    };

    let (
        (parses_after_first, parses_after_304, parses_after_change),
        (failed_reqs, retried, outcomes, report),
    ) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 40-day interval exceeds Response cache's 30-day ceiling.
            let interval_ms = 40 * 86_400_000u64;
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "cond-304",
                        "seeds": [seed("https://shop.test/cond")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": interval_ms },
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
            let _ = progress_matching(
                client,
                "cond-304",
                |p| p["idle"] == true && visit_count.get() == 1,
                &mut handler,
            )
            .await;
            let p1 = work.read(goodfetch_counted_work::Row::PageParses);

            // Advance 40 days -> conditional GET -> 304 -> unchanged, 0 parses, no handler.
            advance(Duration::from_hours(40 * 24)).await;
            let _ = progress_matching(
                client,
                "cond-304",
                |p| p["idle"] == true && p["requests"]["unchanged"] == 1,
                &mut handler,
            )
            .await;
            let p2 = work.read(goodfetch_counted_work::Row::PageParses);
            assert_eq!(visit_count.get(), 1, "304 must not invoke handler");

            let failed_reqs = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": "cond-304" }),
                    &mut handler,
                )
                .await;
            let retried = client
                .call(
                    "run.retry_failed",
                    json!({ "run_id": "cond-304" }),
                    &mut handler,
                )
                .await;

            // Now site changes to v2 -> next revisit gets 200 -> handler runs.
            version.store(2, std::sync::atomic::Ordering::SeqCst);
            advance(Duration::from_hours(40 * 24)).await;
            let _ = progress_matching(
                client,
                "cond-304",
                |p| p["idle"] == true && visit_count.get() == 2,
                &mut handler,
            )
            .await;
            let p3 = work.read(goodfetch_counted_work::Row::PageParses);

            let report = client
                .call("run.finish", json!({ "run_id": "cond-304" }), &mut handler)
                .await;
            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "cond-304" }),
                    &mut handler,
                )
                .await;
            ((p1, p2, p3), (failed_reqs, retried, outcomes, report))
        },
    )
    .0;

    assert_eq!(
        parses_after_304, parses_after_first,
        "a 304 revisit must add 0 Page analysis parses"
    );
    assert_eq!(
        parses_after_change,
        parses_after_first + 1,
        "a changed 200 revisit must compute its Page signature in the single Page analysis with no extra parse"
    );
    assert_eq!(
        failed_reqs["result"]["requests"]
            .as_array()
            .map_or(99, Vec::len),
        0,
        "unchanged must not appear in run.failed_requests: {failed_reqs}"
    );
    assert_eq!(
        retried["result"]["readmitted"], 0,
        "run.retry_failed must not retry unchanged: {retried}"
    );
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(report["result"]["requests"]["failed"], 0, "{report}");

    let reqs = site.recorded.lock().unwrap();
    assert_eq!(reqs.len(), 3, "expected 3 HTTP requests, got {reqs:?}");
    assert!(
        reqs[1]
            .1
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("if-none-match") && v == "\"v1\""),
        "revisit must send stored ETag in If-None-Match: {:?}",
        reqs[1].1
    );
    assert!(
        reqs[1].1.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("if-modified-since") && v == "Mon, 05 Jan 2026 08:00:00 GMT"
        }),
        "revisit must send stored Last-Modified in If-Modified-Since: {:?}",
        reqs[1].1
    );
    let kinds: Vec<&str> = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["kind"].as_str())
        .collect();
    // Continuous crawls keep only the latest outcome row per URL while counters
    // retain every revisit outcome (issue 1867, ADR 0139).
    assert_eq!(kinds, vec!["succeeded"]);
    assert_eq!(report["result"]["freshness"]["unchanged"], 1, "{report}");
    assert_eq!(report["result"]["freshness"]["changed"], 1, "{report}");
}

/// `revisit.change_check` modes (`conditional+signature`, `conditional`,
/// `signature`, `none`), `revisit.on_unchanged` (`skip`, `handler`), and
/// `config.explain` yielding on a batch crawl (ADR 0139).
///
/// Covers: `setting:revisit.change_check`, `setting:revisit.on_unchanged`, `operation:config.explain`
#[test]
fn revisit_change_check_and_on_unchanged_modes() {
    let env = TestEnv::new();
    let site =
        std::sync::Arc::new(ScriptedSite {
            recorded: std::sync::Mutex::new(Vec::new()),
            respond: Box::new(move |_| {
                // Always returns 200 with identical body & ETag (ignores conditional headers).
                (
                200,
                vec![
                    ("content-type".to_owned(), "text/html; charset=utf-8".to_owned()),
                    ("etag".to_owned(), "\"same\"".to_owned()),
                ],
                "<!doctype html><html><body><h1>Stable</h1><p>Unchanged content</p></body></html>"
                    .to_owned(),
            )
            }),
        });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let calls_by_label =
        std::cell::RefCell::new(std::collections::BTreeMap::<String, usize>::new());
    let mut handler = |params: &Value| {
        let label = params["crawl_request"]["label"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        *calls_by_label.borrow_mut().entry(label).or_default() += 1;
        Reply::Records(Vec::new())
    };

    let (explained, report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["revisit.change_check", "revisit.on_unchanged"],
                        "settings": {
                            "revisit": { "change_check": "signature", "on_unchanged": "handler" }
                        }
                    }),
                    &mut handler,
                )
                .await;
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "modes",
                        "seeds": [
                            { "url": "https://shop.test/cs", "label": "cs" },
                            { "url": "https://shop.test/cond", "label": "cond" },
                            { "url": "https://shop.test/sig", "label": "sig" },
                            { "url": "https://shop.test/none", "label": "none" },
                            { "url": "https://shop.test/run-handler", "label": "run_handler" },
                        ],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                        },
                        "labels": {
                            "cs": { "settings": { "revisit": { "policy": { "kind": "every", "interval": 5_000 }, "change_check": "conditional+signature" } } },
                            "cond": { "settings": { "revisit": { "policy": { "kind": "every", "interval": 5_000 }, "change_check": "conditional" } } },
                            "sig": { "settings": { "revisit": { "policy": { "kind": "every", "interval": 5_000 }, "change_check": "signature" } } },
                            "none": { "settings": { "revisit": { "policy": { "kind": "every", "interval": 5_000 }, "change_check": "none" } } },
                            "run_handler": { "settings": { "revisit": { "policy": { "kind": "every", "interval": 5_000 }, "change_check": "signature", "on_unchanged": "handler" } } },
                        },
                    }),
                    &mut handler,
                )
                .await;
            let _ = progress_matching(
                client,
                "modes",
                |p| p["idle"] == true && p["requests"]["succeeded"] == 5,
                &mut handler,
            )
            .await;
            // Advance 5s for one revisit of all 5 URLs.
            advance(Duration::from_secs(5)).await;
            let _ = progress_matching(
                client,
                "modes",
                |p| p["idle"] == true && p["requests"]["unchanged"] == 2 && site.recorded.lock().unwrap().len() >= 10,
                &mut handler,
            )
            .await;
            let report = client
                .call("run.finish", json!({ "run_id": "modes" }), &mut handler)
                .await;
            (explained, report)
        },
    )
    .0;

    // config.explain marks both inactive on batch crawl.
    for setting in explained["result"]["settings"].as_array().unwrap() {
        assert_eq!(
            setting["yields_to"]["key"], "crawl.continuous.enabled",
            "{setting}"
        );
        assert_eq!(setting["yields_to"]["value"], false, "{setting}");
    }

    let counts = calls_by_label.borrow();
    // `cs` and `sig` saw matching signature -> skipped handler on revisit (1 call each).
    assert_eq!(counts.get("cs").copied(), Some(1), "{counts:?}");
    assert_eq!(counts.get("sig").copied(), Some(1), "{counts:?}");
    // `cond` treats every 200 as changed; `none` skips checks; `run_handler` runs handler on unchanged -> 2 calls each.
    assert_eq!(counts.get("cond").copied(), Some(2), "{counts:?}");
    assert_eq!(counts.get("none").copied(), Some(2), "{counts:?}");
    assert_eq!(counts.get("run_handler").copied(), Some(2), "{counts:?}");
    assert_eq!(report["result"]["requests"]["unchanged"], 2, "{report}");

    // Verify `sig` and `none` sent NO If-None-Match header on revisit, while `cs` and `cond` did.
    let reqs = site.recorded.lock().unwrap();
    let revisit_has_inm = |path: &str| {
        reqs.iter()
            .filter(|(u, _)| u.ends_with(path))
            .nth(1)
            .is_some_and(|(_, h)| {
                h.iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("if-none-match"))
            })
    };
    assert!(
        revisit_has_inm("/cs"),
        "conditional+signature must send If-None-Match"
    );
    assert!(
        revisit_has_inm("/cond"),
        "conditional must send If-None-Match"
    );
    assert!(
        !revisit_has_inm("/sig"),
        "signature must send no validators"
    );
    assert!(!revisit_has_inm("/none"), "none must send no validators");
}

/// A URL last served by a browser tier uses `signature` on revisit whatever
/// `revisit.change_check` says (sending no validators), and the Run report
/// notes it with `revisit_browser_signature` (ADR 0139).
///
/// Covers: `setting:revisit.change_check`, `setting:revisit.on_unchanged`
#[test]
fn browser_tier_last_served_revisit_uses_signature_and_warns() {
    let env = TestEnv::new();
    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |_| {
            (
                200,
                vec![
                    (
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    ),
                    ("etag".to_owned(), "\"browser-etag\"".to_owned()),
                ],
                "<!doctype html><html><body><h1>Browser Page</h1><p>Stable</p></body></html>"
                    .to_owned(),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let calls = Rc::new(Cell::new(0usize));
    let calls_h = Rc::clone(&calls);
    let mut handler = move |_: &Value| {
        calls_h.set(calls_h.get() + 1);
        Reply::Records(Vec::new())
    };

    // Pass 1: initial visit records signature + etag, then stop cleanly.
    let _ = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "browser-sig",
                        "seeds": [seed("https://shop.test/browser")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "conditional+signature",
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            let _ = progress_matching(
                client,
                "browser-sig",
                |p| p["idle"] == true && calls.get() == 1,
                &mut handler,
            )
            .await;
            client
                .call("run.stop", json!({ "run_id": "browser-sig" }), &mut handler)
                .await
        },
    )
    .0;

    // Mark the persisted revisit row as last served by the `browser` tier.
    let conn = super::run_file(&env, "browser-sig");
    conn.execute("UPDATE revisits SET last_tier = 'browser'", [])
        .unwrap();
    drop(conn);

    // Pass 2: resume — revisit must skip conditional headers, use signature,
    // end unchanged with no handler call, and emit `revisit_browser_signature`.
    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "browser-sig",
                        "seeds": [seed("https://shop.test/browser")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "conditional+signature",
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "browser-sig",
                |p| p["idle"] == true && p["requests"]["unchanged"] == 1,
                &mut handler,
            )
            .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "browser-sig" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(
        calls.get(),
        1,
        "unchanged browser-tier revisit must not call handler"
    );
    let reqs = site.recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2, "expected 2 HTTP requests, got {reqs:?}");
    assert!(
        !reqs[1]
            .1
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("if-none-match")),
        "browser-tier revisit must not send If-None-Match: {:?}",
        reqs[1].1
    );
    let warnings = report["result"]["warnings"]
        .as_array()
        .expect("report warnings");
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == "revisit_browser_signature"),
        "expected revisit_browser_signature warning in report: {warnings:?}"
    );
}

/// A domain whose Politeness (ADR 0086: 1s delay, 1 in flight) cannot keep up
/// with its revisit interval falls behind: no request is sent sooner than
/// Politeness allows, and the Run report carries `revisit_domain_behind`
/// (ADR 0004, ADR 0139).
#[test]
fn domain_behind_under_politeness_reports_warning_and_respects_delay() {
    let env = TestEnv::new();
    let timestamps = std::sync::Arc::new(std::sync::Mutex::new(Vec::<tokio::time::Instant>::new()));
    let recorded_ts = std::sync::Arc::clone(&timestamps);
    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |_| {
            recorded_ts
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            (
                200,
                vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                "<!doctype html><html><body><h1>Slow</h1><p>Body</p></body></html>".to_owned(),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "behind-politeness",
                        "seeds": [seed("https://slow.test/a")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                            "politeness": { "domain": { "delay": 1_000, "concurrency": 1 } },
                        },
                        "labels": every_label(400),
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");
            // First visit finishes at t=0; revisit is due at t=400ms, while
            // Politeness holds `slow.test` until t=1000ms.
            let _ = progress_matching(
                client,
                "behind-politeness",
                |p| p["idle"] == true && p["requests"]["succeeded"] == 1,
                &mut handler,
            )
            .await;
            advance(Duration::from_millis(500)).await;
            advance(Duration::from_millis(700)).await;
            let _ = progress_matching(
                client,
                "behind-politeness",
                |p| p["idle"] == true && timestamps.lock().unwrap().len() >= 2,
                &mut handler,
            )
            .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "behind-politeness" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    let times = timestamps.lock().unwrap();
    assert!(
        times.len() >= 2,
        "expected at least 2 requests, got {}",
        times.len()
    );
    for pair in times.windows(2) {
        assert!(
            pair[1].saturating_duration_since(pair[0]) >= Duration::from_millis(1_000),
            "politeness 1s delay violated: {:?}",
            pair[1].saturating_duration_since(pair[0])
        );
    }
    let warnings = report["result"]["warnings"]
        .as_array()
        .expect("report warnings");
    assert!(
        warnings.iter().any(|w| w["code"] == "revisit_domain_behind"
            && w["message"]
                .as_str()
                .is_some_and(|m| m.contains("slow.test"))),
        "expected revisit_domain_behind warning for slow.test: {warnings:?}"
    );
}

/// Only first visits are evidence for Learned rules and trap paths: a run of
/// 105 identical revisits under `/items/{number}` never closes the path as
/// `trap_path`, and a newly added `/items/2` is still admitted and handled
/// (ADR 0005, ADR 0139).
#[test]
fn revisits_never_teach_learned_rules_or_trap_paths() {
    let env = TestEnv::new();
    let seen = Rc::new(Cell::new(0_u32));
    let seen_h = Rc::clone(&seen);
    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |_| {
            (
                200,
                vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                "<!doctype html><html><head><title>Item</title></head><body><main><p>Same body</p></main></body></html>"
                    .to_owned(),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let mut handler = move |_: &Value| {
        seen_h.set(seen_h.get() + 1);
        Reply::Records(Vec::new())
    };

    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "no-revisit-trap",
                        "seeds": [seed("https://shop.test/items/1")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                            "politeness": { "domain": { "delay": 0 } },
                        },
                        "labels": every_label(1_000),
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");
            // Drive 105 visits (1 first visit + 104 revisits), past ADR 0005's
            // 100-page trap_path threshold.
            for target in 1..=105 {
                let _ = progress_matching(
                    client,
                    "no-revisit-trap",
                    |p| p["idle"] == true && seen.get() >= target,
                    &mut handler,
                )
                .await;
                if target < 105 {
                    advance(Duration::from_millis(1_100)).await;
                }
            }
            // Add a second URL under the same `/items/{number}` pattern: it
            // must be admitted (not refused as `trap_path`) and handled.
            let added = client
                .call(
                    "run.add_seed",
                    json!({
                        "run_id": "no-revisit-trap",
                        "seed": seed("https://shop.test/items/2"),
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(
                added["result"]["kind"], "added",
                "second item under /items/{{number}} must not be refused as trap_path: {added}"
            );
            let _ = progress_matching(
                client,
                "no-revisit-trap",
                |p| p["idle"] == true && seen.get() >= 106,
                &mut handler,
            )
            .await;
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "no-revisit-trap" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    let learned = report["result"]["learned_rules"]
        .as_array()
        .expect("learned_rules array");
    assert!(
        learned.is_empty(),
        "revisits must not teach any learned rules or trap paths: {learned:?}"
    );
}

/// Test double for `CleanUpVersions` that starts on `v1`, then exposes `v2`
/// once `published` flips to true, recording version/date/switches into run
/// state just as `goodfetch-page::Versions` does.
struct SwitchableRules {
    v1_digest: String,
    v1_published: std::time::SystemTime,
    v2_digest: String,
    v2_published: std::time::SystemTime,
    v2_available: std::sync::atomic::AtomicBool,
    switched: std::sync::atomic::AtomicBool,
    refresh_calls: std::sync::atomic::AtomicUsize,
}

impl SwitchableRules {
    fn new() -> std::sync::Arc<Self> {
        let base = std::time::UNIX_EPOCH + Duration::from_hours(490_000);
        std::sync::Arc::new(Self {
            v1_digest: format!("sha256:{:064}", 1),
            v1_published: base,
            v2_digest: format!("sha256:{:064}", 2),
            v2_published: base + Duration::from_hours(24),
            v2_available: std::sync::atomic::AtomicBool::new(false),
            switched: std::sync::atomic::AtomicBool::new(false),
            refresh_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn publish_v2(&self) {
        self.v2_available
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl goodfetch_engine::runs::CleanUpVersions for SwitchableRules {
    fn choose<'a>(
        &'a self,
        _context: goodfetch_engine::runs::RulesContext<'a>,
    ) -> goodfetch_engine::runs::Answering<
        'a,
        Result<goodfetch_engine::runs::Chosen, goodfetch_engine::CallError>,
    > {
        let digest = self.v1_digest.clone();
        let published_at = Some(self.v1_published);
        Box::pin(async move {
            Ok(goodfetch_engine::runs::Chosen {
                digest,
                published_at,
                fallback: None,
            })
        })
    }

    fn held<'a>(
        &'a self,
        run: &'a goodfetch_engine::runs::RunParts,
        holding: goodfetch_engine::runs::Holding,
        _context: goodfetch_engine::runs::RulesContext<'a>,
    ) -> goodfetch_engine::runs::Answering<'a, ()> {
        let digest = self.v1_digest.clone();
        let published_at = self.v1_published;
        Box::pin(async move {
            if holding == goodfetch_engine::runs::Holding::Resumed {
                run.state
                    .write_deferred(move |connection| {
                        goodfetch_engine::run_state::run_row::set_clean_up_version(
                            connection,
                            &digest,
                            published_at,
                        )
                    })
                    .await
                    .unwrap();
            }
        })
    }

    fn refresh<'a>(
        &'a self,
        run: &'a goodfetch_engine::runs::RunParts,
        context: goodfetch_engine::runs::RulesContext<'a>,
    ) -> goodfetch_engine::runs::Answering<'a, Option<goodfetch_engine::runs::Switched>> {
        self.refresh_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let should_switch = self.v2_available.load(std::sync::atomic::Ordering::SeqCst)
            && !self
                .switched
                .swap(true, std::sync::atomic::Ordering::SeqCst);
        if !should_switch {
            return Box::pin(async { None });
        }
        let from_version = self.v1_digest.clone();
        let to_version = self.v2_digest.clone();
        let published_at = self.v2_published;
        let switched_at = std::time::SystemTime::from(context.clock.timestamp());
        Box::pin(async move {
            let switch = goodfetch_protocol::clean_up_rules::CleanUpRulesSwitch {
                from_version: from_version.clone(),
                to_version: to_version.clone(),
                published_at,
                switched_at,
            };
            run.state
                .write(move |connection| {
                    goodfetch_engine::run_state::run_row::set_clean_up_version(
                        connection,
                        &switch.to_version,
                        switch.published_at,
                    )?;
                    goodfetch_engine::run_state::run_row::record_clean_up_switch(
                        connection, &switch,
                    )
                })
                .await
                .unwrap();
            Some(goodfetch_engine::runs::Switched {
                from_version,
                to_version,
                published_at,
                switched_at,
            })
        })
    }
}

fn engine_with_rules(rules: std::sync::Arc<SwitchableRules>) -> goodfetch_engine::Engine {
    let identity = goodfetch_engine::Identity {
        product: goodfetch_protocol::catalog::Product::Foxhound,
        product_version: goodfetch_protocol::connection::ProductVersion::parse("1.4.0").unwrap(),
        channel: goodfetch_engine::Channel::CratesIo,
    };
    let composition = goodfetch_engine::Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(goodfetch_sink::contribution())
        .with(crate::contribution(
            super::tiers(),
            goodfetch_sink::Sinks::new(),
        ))
        .with(goodfetch_engine::Contribution::new("test-clean-up").with_clean_up_versions(rules));
    goodfetch_engine::Engine::new(identity, &composition).unwrap()
}

/// Under `clean_up.follow_latest` (on by default in a Continuous crawl),
/// the Run adopts a newly published Clean-up rules version at its next Safe
/// point, stamps subsequent Records' Provenance with the new version so
/// change tracking reports the crossing, and records the version, date and
/// switch in its Run report (ADR 0047, ADR 0139, #1873).
///
/// Covers: `setting:clean_up.follow_latest`, `setting:crawl.continuous.enabled`
#[test]
fn a_continuous_crawl_adopts_new_clean_up_rules_at_its_next_safe_point_and_reports_version_date_and_crossing()
 {
    let env = TestEnv::new();
    let rules = SwitchableRules::new();
    let engine = engine_with_rules(std::sync::Arc::clone(&rules));
    let seen = Rc::new(Cell::new(0_u64));
    let seen_h = Rc::clone(&seen);
    let mut handler = move |_params: &Value| {
        let visit = seen_h.get() + 1;
        seen_h.set(visit);
        Reply::Records(vec![json!({ "visit": visit })])
    };

    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "follow-latest",
                        "labels": every_label(1_000),
                        "datasets": [{ "name": "pages" }],
                        "seeds": [seed("https://news.test/front")],
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");
            let _ = progress_matching(
                client,
                "follow-latest",
                |p| p["idle"] == true && seen.get() >= 1,
                &mut handler,
            )
            .await;

            // Publish v2 while idle, then advance clock past revisit interval.
            rules.publish_v2();
            advance(Duration::from_millis(1_100)).await;
            let _ = progress_matching(
                client,
                "follow-latest",
                |p| p["idle"] == true && seen.get() >= 2,
                &mut handler,
            )
            .await;

            client
                .call(
                    "run.finish",
                    json!({ "run_id": "follow-latest" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    let connection = super::run_file(&env, "follow-latest");
    let items = goodfetch_dataset::read(
        &connection,
        goodfetch_dataset::Query {
            dataset: "pages",
            after: 0,
            through: None,
            wall: None,
        },
        10,
    )
    .unwrap();
    assert_eq!(items.len(), 2);
    let first = &items[0].provenance;
    let second = &items[1].provenance;
    assert_eq!(
        first.clean_up_rules.as_deref(),
        Some(rules.v1_digest.as_str())
    );
    assert_eq!(
        second.clean_up_rules.as_deref(),
        Some(rules.v2_digest.as_str())
    );
    assert_eq!(
        first.clean_up_rules_crossing(second),
        Some(
            goodfetch_protocol::foxhound::provenance::CleanUpRulesCrossing {
                from_version: Some(rules.v1_digest.clone()),
                to_version: Some(rules.v2_digest.clone()),
            }
        )
    );

    let report_rules = &report["result"]["clean_up_rules"];
    assert_eq!(report_rules["version"], rules.v2_digest);
    assert!(report_rules["published_at"].is_string());
    let switches = report_rules["switches"].as_array().expect("switches array");
    assert_eq!(switches.len(), 1);
    assert_eq!(switches[0]["from_version"], rules.v1_digest);
    assert_eq!(switches[0]["to_version"], rules.v2_digest);
    assert!(switches[0]["published_at"].is_string());
    assert!(switches[0]["switched_at"].is_string());
}

/// `clean_up.follow_latest: false` keeps the Clean-up rules pinned for the
/// Continuous crawl's whole life (ADR 0047, #1873).
///
/// Covers: `setting:clean_up.follow_latest`
#[test]
fn clean_up_follow_latest_false_keeps_rules_pinned_in_a_continuous_crawl() {
    let env = TestEnv::new();
    let rules = SwitchableRules::new();
    let engine = engine_with_rules(std::sync::Arc::clone(&rules));
    let seen = Rc::new(Cell::new(0_u64));
    let seen_h = Rc::clone(&seen);
    let mut handler = move |_params: &Value| {
        let visit = seen_h.get() + 1;
        seen_h.set(visit);
        Reply::Records(vec![json!({ "visit": visit })])
    };

    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "pinned-rules",
                        "labels": every_label(1_000),
                        "datasets": [{ "name": "pages" }],
                        "seeds": [seed("https://news.test/front")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "clean_up": { "follow_latest": false },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");
            let _ = progress_matching(
                client,
                "pinned-rules",
                |p| p["idle"] == true && seen.get() >= 1,
                &mut handler,
            )
            .await;

            rules.publish_v2();
            advance(Duration::from_millis(1_100)).await;
            let _ = progress_matching(
                client,
                "pinned-rules",
                |p| p["idle"] == true && seen.get() >= 2,
                &mut handler,
            )
            .await;

            client
                .call(
                    "run.finish",
                    json!({ "run_id": "pinned-rules" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(
        rules
            .refresh_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "refresh must not run when clean_up.follow_latest is false"
    );
    let connection = super::run_file(&env, "pinned-rules");
    let items = goodfetch_dataset::read(
        &connection,
        goodfetch_dataset::Query {
            dataset: "pages",
            after: 0,
            through: None,
            wall: None,
        },
        10,
    )
    .unwrap();
    assert_eq!(items.len(), 2);
    let first = &items[0].provenance;
    let second = &items[1].provenance;
    assert_eq!(
        first.clean_up_rules.as_deref(),
        Some(rules.v1_digest.as_str())
    );
    assert_eq!(
        second.clean_up_rules.as_deref(),
        Some(rules.v1_digest.as_str())
    );
    assert_eq!(first.clean_up_rules_crossing(second), None);
    assert_eq!(
        report["result"]["clean_up_rules"]["version"],
        rules.v1_digest
    );
    assert!(report["result"]["clean_up_rules"]["switches"].is_null());
}

/// `clean_up.follow_latest` is off by default in a batch crawl (#1873).
///
/// Covers: `setting:clean_up.follow_latest`
#[test]
fn clean_up_follow_latest_is_off_by_default_in_a_batch_crawl() {
    let env = TestEnv::new();
    let rules = SwitchableRules::new();
    rules.publish_v2();
    let engine = engine_with_rules(std::sync::Arc::clone(&rules));
    let mut handler = |_params: &Value| Reply::Records(vec![json!({ "ok": true })]);

    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "batch-pinned",
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "seeds": [seed("https://news.test/front")],
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "batch-pinned" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(
        rules
            .refresh_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "batch crawl must not refresh Clean-up rules by default"
    );
    assert_eq!(
        report["result"]["clean_up_rules"]["version"],
        rules.v1_digest
    );
    assert!(report["result"]["clean_up_rules"]["switches"].is_null());
}

/// A revisit whose fetch fails retryably keeps the URL's coverage, shows in
/// `run.failed_requests` as its latest outcome, and is due again after
/// `revisit.on_error` (a Label setting, 2 h default; inactive on batch crawls).
///
/// Covers: `setting:revisit.on_error`, `setting:revisit.gone_after`, `operation:run.failed_requests`, `operation:config.explain`
#[test]
fn revisit_on_error_reschedules_failed_revisit_and_keeps_coverage() {
    let env = TestEnv::new();
    let calls = Rc::new(Cell::new(0usize));
    let calls_h = Rc::clone(&calls);
    let mut handler = move |_: &Value| {
        let n = calls_h.get();
        calls_h.set(n + 1);
        // Visit 1 (n=0) succeeds; revisit 1 (n=1) fails retryably;
        // revisit 2 after revisit.on_error (n=2) succeeds.
        if n == 1 {
            Reply::Fails("response_unavailable", true)
        } else {
            Reply::Records(Vec::new())
        }
    };

    let (explained, failed_mid, failed_after, report) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained_defaults = client
                .call(
                    "config.explain",
                    json!({ "keys": ["revisit.on_error", "revisit.gone_after"] }),
                    &mut answer_all,
                )
                .await;
            let explained_yields = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["revisit.on_error", "revisit.gone_after"],
                        "settings": { "revisit": { "on_error": 60_000, "gone_after": 3 } },
                    }),
                    &mut answer_all,
                )
                .await;
            let explained = json!({ "defaults": explained_defaults, "yields": explained_yields });

            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "on-error",
                        "seeds": [seed("https://shop.test/flaky")],
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "retry": { "max": 0 },
                            },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "none",
                                        "on_error": 30_000,
                                    }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");

            // First visit settles and goes idle.
            let _ =
                progress_matching(client, "on-error", |p| p["idle"] == true, &mut handler).await;
            assert_eq!(calls.get(), 1);

            // Advance 5 s: revisit 1 runs and ends failed retryably.
            advance(Duration::from_secs(5)).await;
            let p_failed = progress_matching(
                client,
                "on-error",
                |p| p["idle"] == true && p["requests"]["failed"] == 1,
                &mut handler,
            )
            .await;
            assert!(
                p_failed.get("next_due_at").is_some_and(|v| !v.is_null()),
                "failed retryable revisit must schedule next_due_at after revisit.on_error: {p_failed}"
            );
            assert_eq!(calls.get(), 2, "expected 1 initial + 1 failed revisit");

            let failed_mid = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": "on-error" }),
                    &mut handler,
                )
                .await;

            // Advance 15 s (< 30 s revisit.on_error): must NOT revisit yet.
            advance(Duration::from_secs(15)).await;
            tokio::task::yield_now().await;
            assert_eq!(
                calls.get(),
                2,
                "revisit must not run before revisit.on_error elapses"
            );

            // Advance remaining 15 s (total 30 s): revisit 2 runs and succeeds.
            advance(Duration::from_secs(15)).await;
            let _ = progress_matching(
                client,
                "on-error",
                |p| {
                    p["idle"] == true
                        && p["requests"]["succeeded"] == 1
                        && p["requests"]["failed"] == 0
                },
                &mut handler,
            )
            .await;
            assert_eq!(calls.get(), 3);

            let failed_after = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": "on-error" }),
                    &mut handler,
                )
                .await;

            let report = client
                .call("run.finish", json!({ "run_id": "on-error" }), &mut handler)
                .await;
            (explained, failed_mid, failed_after, report)
        },
    );

    let defaults = explained["defaults"]["result"]["settings"]
        .as_array()
        .unwrap();
    let on_error = defaults
        .iter()
        .find(|s| s["key"] == "revisit.on_error")
        .unwrap();
    assert_eq!(
        on_error["value"], 7_200_000,
        "default revisit.on_error must be 2 hours: {on_error}"
    );
    let gone_after = defaults
        .iter()
        .find(|s| s["key"] == "revisit.gone_after")
        .unwrap();
    assert_eq!(
        gone_after["value"], 1,
        "default revisit.gone_after must be 1: {gone_after}"
    );
    let yields = explained["yields"]["result"]["settings"]
        .as_array()
        .unwrap();
    let on_error_y = yields
        .iter()
        .find(|s| s["key"] == "revisit.on_error")
        .unwrap();
    assert_eq!(
        on_error_y["yields_to"]["key"], "crawl.continuous.enabled",
        "{on_error_y}"
    );
    let gone_after_y = yields
        .iter()
        .find(|s| s["key"] == "revisit.gone_after")
        .unwrap();
    assert_eq!(
        gone_after_y["yields_to"]["key"], "crawl.continuous.enabled",
        "{gone_after_y}"
    );

    let mid_reqs = failed_mid["result"]["requests"].as_array().unwrap();
    assert_eq!(
        mid_reqs.len(),
        1,
        "failed revisit must show in run.failed_requests: {failed_mid}"
    );
    assert_eq!(mid_reqs[0]["request"]["url"], "https://shop.test/flaky");
    assert_eq!(mid_reqs[0]["kind"], "failed", "{failed_mid}");

    let after_reqs = failed_after["result"]["requests"].as_array().unwrap();
    assert!(
        after_reqs.is_empty(),
        "recovered revisit must leave run.failed_requests: {failed_after}"
    );

    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(report["result"]["completeness"], "complete", "{report}");
    assert_eq!(report["result"]["requests"]["succeeded"], 1, "{report}");
}

/// A URL answering 404 or 410 on `revisit.gone_after` revisits in a row ends
/// `gone` (`OutcomeKind::Gone`, `Ending::Gone`), runs no handler, is never due
/// again, and no longer counts as overdue (#1843).
///
/// Covers: `setting:revisit.gone_after`, `setting:revisit.on_error`, `operation:run.outcomes`, `operation:run.failed_requests`
#[test]
fn revisit_gone_after_ends_dead_url_gone_and_stops_revisiting() {
    let env = TestEnv::new();
    let once_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let twice_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let once_c = std::sync::Arc::clone(&once_hits);
    let twice_c = std::sync::Arc::clone(&twice_hits);

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let html_headers = vec![("content-type".to_owned(), "text/html".to_owned())];
            match hop.url.path() {
                "/gone-once" => {
                    let n = once_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        (
                            200,
                            html_headers,
                            "<html><body><h1>Alive</h1></body></html>".to_owned(),
                        )
                    } else {
                        (
                            410,
                            html_headers,
                            "<html><body>Gone</body></html>".to_owned(),
                        )
                    }
                }
                "/gone-twice" => {
                    let n = twice_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    match n {
                        // 0: initial 200; 1: 404 (streak 1/2); 2: 200 (resets streak to 0);
                        // 3: 404 (streak 1/2); 4: 410 (streak 2/2 -> gone).
                        0 | 2 => (
                            200,
                            html_headers,
                            format!("<html><body><h1>Alive v{n}</h1></body></html>"),
                        ),
                        1 | 3 => (
                            404,
                            html_headers,
                            "<html><body>Not found</body></html>".to_owned(),
                        ),
                        _ => (
                            410,
                            html_headers,
                            "<html><body>Gone</body></html>".to_owned(),
                        ),
                    }
                }
                _ => (200, html_headers, "<html><body>ok</body></html>".to_owned()),
            }
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let handler_calls = Rc::new(Cell::new(0usize));
    let handler_calls_h = Rc::clone(&handler_calls);
    let mut handler = move |_: &Value| {
        handler_calls_h.set(handler_calls_h.get() + 1);
        Reply::Records(Vec::new())
    };

    let (gone_outcomes, failed_end, idle_after, report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "gone-run",
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                        "labels": {
                            "fast": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "none",
                                    }
                                }
                            },
                            "patient": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "none",
                                        "gone_after": 2,
                                        "on_error": 10_000,
                                    }
                                }
                            },
                        },
                        "seeds": [
                            { "url": "https://shop.test/gone-once", "label": "fast" },
                            { "url": "https://shop.test/gone-twice", "label": "patient" },
                        ],
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "crawl.start failed: {started}");

            // First visits settle (2 handler calls).
            let _ =
                progress_matching(client, "gone-run", |p| p["idle"] == true, &mut handler).await;
            assert_eq!(handler_calls.get(), 2);

            // +5 s: /gone-once gets 410 -> gone immediately; /gone-twice gets 404 (1 of 2 -> failed).
            advance(Duration::from_secs(5)).await;
            let _ = progress_matching(
                client,
                "gone-run",
                |p| p["idle"] == true && p["requests"]["gone"] == 1 && p["requests"]["failed"] == 1,
                &mut handler,
            )
            .await;
            assert_eq!(
                handler_calls.get(),
                2,
                "404/410 revisits must not run handler"
            );

            // +10 s (revisit.on_error): /gone-twice gets 200 -> streak resets, handler runs (3).
            advance(Duration::from_secs(10)).await;
            let _ = progress_matching(
                client,
                "gone-run",
                |p| {
                    p["idle"] == true
                        && p["requests"]["gone"] == 1
                        && p["requests"]["succeeded"] == 1
                        && p["requests"]["failed"] == 0
                },
                &mut handler,
            )
            .await;
            assert_eq!(handler_calls.get(), 3);

            // +5 s: /gone-twice gets 404 (streak 1 of 2 -> failed).
            advance(Duration::from_secs(5)).await;
            let _ = progress_matching(
                client,
                "gone-run",
                |p| p["idle"] == true && p["requests"]["gone"] == 1 && p["requests"]["failed"] == 1,
                &mut handler,
            )
            .await;

            // +10 s: /gone-twice gets 410 (streak 2 of 2 -> gone!).
            advance(Duration::from_secs(10)).await;
            let idle_after = progress_matching(
                client,
                "gone-run",
                |p| p["idle"] == true && p["requests"]["gone"] == 2 && p["requests"]["failed"] == 0,
                &mut handler,
            )
            .await;
            assert_eq!(
                handler_calls.get(),
                3,
                "gone revisits must never run handler"
            );

            // Advance 1 hour: neither gone URL is ever due again.
            let hits_before = site.recorded.lock().unwrap().len();
            advance(Duration::from_secs(3_600)).await;
            tokio::task::yield_now().await;
            assert_eq!(
                site.recorded.lock().unwrap().len(),
                hits_before,
                "gone URLs must never be revisited"
            );

            let gone_outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "gone-run", "kinds": ["gone"] }),
                    &mut handler,
                )
                .await;
            let failed_end = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": "gone-run" }),
                    &mut handler,
                )
                .await;
            let report = client
                .call("run.finish", json!({ "run_id": "gone-run" }), &mut handler)
                .await;
            (gone_outcomes, failed_end, idle_after, report)
        },
    )
    .0;

    assert!(
        idle_after.get("next_due_at").is_none_or(Value::is_null),
        "when all URLs are gone, next_due_at must be absent/null: {idle_after}"
    );
    let outcomes = gone_outcomes["result"]["outcomes"].as_array().unwrap();
    assert_eq!(
        outcomes.len(),
        2,
        "expected 2 gone outcomes: {gone_outcomes}"
    );
    assert!(
        outcomes.iter().all(|o| o["kind"] == "gone"),
        "expected kind == gone: {gone_outcomes}"
    );
    assert!(
        failed_end["result"]["requests"]
            .as_array()
            .unwrap()
            .is_empty(),
        "gone URLs must not remain in run.failed_requests: {failed_end}"
    );
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(report["result"]["completeness"], "complete", "{report}");
    assert_eq!(report["result"]["requests"]["gone"], 2, "{report}");

    // Verify neither gone URL has a due timestamp in the run file (never overdue).
    let connection = super::run_file(&env, "gone-run");
    let rows = goodfetch_frontier::revisit::read_all(&connection).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|r| r.next_visit_at.is_none()),
        "gone URLs must have next_visit_at = None so they never count as overdue: {rows:?}"
    );
    assert_eq!(once_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(twice_hits.load(std::sync::atomic::Ordering::SeqCst), 5);
}

/// `revisit.policy` defaults to `adaptive` (initial 1 day, min 1 hour, max
/// 30 days, both rates 0.5) and rejects invalid `min > max`, rates outside
/// `(0, 1]`, and `target_freshness` outside `(0, 1)` with `setting_invalid`
/// (ADR 0139; issue 1845).
///
/// Covers: `setting:revisit.policy`, `setting:crawl.continuous.enabled`
#[test]
fn revisit_policy_defaults_to_adaptive_and_rejects_invalid_settings() {
    let env = TestEnv::new();
    let (explained, bad_min_max, bad_rate, bad_target) = crawl_connected(
        &json!({}),
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "keys": ["revisit.policy"],
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                    }),
                    &mut answer_all,
                )
                .await;
            let start_with = |run_id: &str, policy: Value| {
                json!({
                    "run_id": run_id,
                    "seeds": [seed("https://example.test/fast")],
                    "settings": { "crawl": { "continuous": { "enabled": true } } },
                    "labels": { "page": { "settings": { "revisit": { "policy": policy } } } }
                })
            };
            let bad_min_max = client
                .call(
                    "crawl.start",
                    start_with(
                        "bad-min-max",
                        json!({ "kind": "adaptive", "min": 5_000, "max": 4_000 }),
                    ),
                    &mut answer_all,
                )
                .await;
            let bad_rate = client
                .call(
                    "crawl.start",
                    start_with(
                        "bad-rate",
                        json!({ "kind": "adaptive", "rate_changed": 0.0 }),
                    ),
                    &mut answer_all,
                )
                .await;
            let bad_target = client
                .call(
                    "crawl.start",
                    start_with(
                        "bad-target",
                        json!({ "kind": "estimated", "target_freshness": 1.0 }),
                    ),
                    &mut answer_all,
                )
                .await;
            (explained, bad_min_max, bad_rate, bad_target)
        },
    );

    assert_eq!(
        explained["result"]["settings"][0]["value"],
        json!({
            "kind": "adaptive",
            "initial": 86_400_000,
            "min": 3_600_000,
            "max": 2_592_000_000_u64,
            "rate_changed": 0.5,
            "rate_unchanged": 0.5,
        }),
        "expected default revisit.policy to be adaptive: {explained}"
    );
    assert_eq!(
        bad_min_max["error"]["data"]["code"], "setting_invalid",
        "{bad_min_max}"
    );
    assert_eq!(
        bad_rate["error"]["data"]["code"], "setting_invalid",
        "{bad_rate}"
    );
    assert_eq!(
        bad_target["error"]["data"]["code"], "setting_invalid",
        "{bad_target}"
    );
}

/// `adaptive` and `estimated` policies clamp URLs changing faster than `min`
/// to `min` and list them in the Run report's `revisits_at_min` (ADR 0139;
/// issue 1845).
///
/// Covers: `setting:revisit.policy`, `setting:crawl.continuous.enabled`
#[test]
fn adaptive_and_estimated_policies_list_fast_urls_in_run_report() {
    let env = TestEnv::new();
    let fast_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let est_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fast_c = std::sync::Arc::clone(&fast_hits);
    let est_c = std::sync::Arc::clone(&est_hits);

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let html_headers = vec![("content-type".to_owned(), "text/html".to_owned())];
            match hop.url.path() {
                "/fast" => {
                    let n = fast_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    (
                        200,
                        html_headers,
                        format!("<html><body>fast v{n}</body></html>"),
                    )
                }
                "/estimated" => {
                    let n = est_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    (
                        200,
                        html_headers,
                        format!("<html><body>est v{n}</body></html>"),
                    )
                }
                _ => (
                    200,
                    html_headers,
                    "<html><body>default</body></html>".to_owned(),
                ),
            }
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let report = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "adaptive-est-run",
                        "seeds": [
                            { "url": "https://example.test/fast", "label": "fast" },
                            { "url": "https://example.test/estimated", "label": "est" },
                        ],
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                        "labels": {
                            "fast": {
                                "settings": {
                                    "revisit": { "policy": {
                                        "kind": "adaptive", "initial": 10_000, "min": 5_000,
                                        "max": 60_000, "rate_changed": 0.5, "rate_unchanged": 0.5
                                    } }
                                }
                            },
                            "est": {
                                "settings": {
                                    "revisit": { "policy": {
                                        "kind": "estimated", "initial": 10_000, "min": 5_000,
                                        "max": 60_000, "target_freshness": 0.9
                                    } }
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");

            for _ in 0..5 {
                let _ = progress_matching(
                    client,
                    "adaptive-est-run",
                    |p| p["idle"] == json!(true),
                    &mut handler,
                )
                .await;
                advance(Duration::from_secs(12)).await;
            }
            let _ = progress_matching(
                client,
                "adaptive-est-run",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            client
                .call(
                    "run.finish",
                    json!({ "run_id": "adaptive-est-run" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let at_min = report["result"]["revisits_at_min"]
        .as_array()
        .expect("revisits_at_min must be listed in Run report");
    let urls: Vec<&str> = at_min.iter().filter_map(Value::as_str).collect();
    assert_eq!(
        urls,
        vec![
            "https://example.test/estimated",
            "https://example.test/fast",
        ],
        "expected both fast-changing URLs listed in Run report: {report}"
    );
}

/// `Cache-Control: max-age`, `Expires`, and `Retry-After` act as revisit floors
/// by default (winning over `revisit.policy`), and each can be switched off
/// individually under `revisit.site_hints.*` (ADR 0139; issue 1849).
///
/// Covers: `setting:revisit.site_hints.cache_control`, `setting:revisit.site_hints.expires`, `setting:revisit.site_hints.retry_after`
#[test]
fn site_caching_headers_are_floors_by_default_and_switchable_individually() {
    let env = TestEnv::new();
    let hits = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        usize,
    >::new()));
    let hits_c = std::sync::Arc::clone(&hits);
    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let path = hop.url.path().to_owned();
            let n = {
                let mut map = hits_c.lock().unwrap();
                let entry = map.entry(path.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let mut headers = vec![("content-type".to_owned(), "text/html".to_owned())];
            match path.as_str() {
                "/cc" | "/off" => {
                    headers.push(("cache-control".to_owned(), "public, max-age=120".to_owned()));
                }
                "/exp" => {
                    headers.push((
                        "date".to_owned(),
                        "Mon, 05 Jan 2026 09:00:00 GMT".to_owned(),
                    ));
                    headers.push((
                        "expires".to_owned(),
                        "Mon, 05 Jan 2026 09:02:00 GMT".to_owned(),
                    ));
                }
                "/ra" => headers.push(("retry-after".to_owned(), "120".to_owned())),
                _ => {}
            }
            (
                200,
                headers,
                format!("<html><body>{path} v{n}</body></html>"),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (explained_batch, report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained_batch = client
                .call(
                    "config.explain",
                    json!({
                        "keys": [
                            "revisit.site_hints.cache_control",
                            "revisit.site_hints.expires",
                            "revisit.site_hints.retry_after",
                        ],
                        "settings": {
                            "crawl": { "continuous": { "enabled": false } },
                            "revisit": {
                                "site_hints": {
                                    "cache_control": false,
                                    "expires": false,
                                    "retry_after": false,
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "site-hints-run",
                        "seeds": [
                            { "url": "https://cc.test/cc", "label": "on" },
                            { "url": "https://exp.test/exp", "label": "on" },
                            { "url": "https://ra.test/ra", "label": "on" },
                            { "url": "https://off.test/off", "label": "cc_off" },
                        ],
                        "settings": { "crawl": { "continuous": { "enabled": true } } },
                        "labels": {
                            "on": { "settings": { "revisit": { "policy": { "kind": "every", "interval": 10_000 } } } },
                            "cc_off": { "settings": { "revisit": {
                                "policy": { "kind": "every", "interval": 10_000 },
                                "site_hints": { "cache_control": false }
                            } } }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ = progress_matching(client, "site-hints-run", |p| p["idle"] == json!(true), &mut handler).await;
            advance(Duration::from_secs(12)).await;
            let _ = progress_matching(client, "site-hints-run", |p| p["idle"] == json!(true), &mut handler).await;
            let report = client.call("run.finish", json!({ "run_id": "site-hints-run" }), &mut handler).await;
            (explained_batch, report)
        },
    )
    .0;

    for setting in explained_batch["result"]["settings"].as_array().unwrap() {
        assert_eq!(
            setting["yields_to"]["key"], "crawl.continuous.enabled",
            "{setting}"
        );
    }
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let map = hits.lock().unwrap();
    assert_eq!(map.get("/cc").copied(), Some(1));
    assert_eq!(map.get("/exp").copied(), Some(1));
    assert_eq!(map.get("/ra").copied(), Some(1));
    assert!(
        map.get("/off").copied().unwrap_or(0) >= 2,
        "expected /off to revisit: {map:?}"
    );
}

/// In a Continuous crawl, sitemaps are re-read as standing sources under
/// `crawl.sitemap.revisit` and `crawl.sitemap.news_revisit`, entries older
/// than `crawl.continuous.max_entry_age` are skipped, and
/// `revisit.site_hints.changefreq` / `priority` are off by default and set
/// the initial revisit interval when on (ADR 0139; issue 1852).
///
/// Covers: `setting:crawl.sitemap.read_lastmod`, `setting:crawl.sitemap.revisit`, `setting:crawl.sitemap.news_revisit`, `setting:crawl.continuous.max_entry_age`, `setting:revisit.site_hints.changefreq`, `setting:revisit.site_hints.priority`
#[test]
fn continuous_crawl_rereads_sitemaps_as_standing_sources_and_honors_changefreq() {
    let env = TestEnv::new();
    let sitemap_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let page_hits = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        usize,
    >::new()));
    let reads_ref = std::sync::Arc::clone(&sitemap_reads);
    let hits_ref = std::sync::Arc::clone(&page_hits);

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let path = hop.url.path().to_owned();
            if path == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            if path == "/news.xml" {
                let n = reads_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let extra = if n >= 2 {
                    "<url><loc>https://news.test/second</loc><news:news><news:publication_date>2026-01-05T09:05:00Z</news:publication_date></news:news></url>"
                } else {
                    ""
                };
                let body = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
        xmlns:news="http://www.google.com/schemas/sitemap-news/0.9">
  <url>
    <loc>https://news.test/first</loc>
    <changefreq>hourly</changefreq>
    <priority>0.9</priority>
    <news:news><news:publication_date>2026-01-05T08:00:00Z</news:publication_date></news:news>
  </url>
  <url>
    <loc>https://news.test/ancient</loc>
    <news:news><news:publication_date>2020-01-01T00:00:00Z</news:publication_date></news:news>
  </url>
  {extra}
</urlset>"#
                );
                return (
                    200,
                    vec![("content-type".to_owned(), "application/xml".to_owned())],
                    body,
                );
            }
            let n = {
                let mut map = hits_ref.lock().unwrap();
                let entry = map.entry(path.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            (
                200,
                vec![("content-type".to_owned(), "text/html".to_owned())],
                format!("<html><body>{path} v{n}</body></html>"),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (explained_batch, report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained_batch = client
                .call(
                    "config.explain",
                    json!({
                        "keys": [
                            "crawl.sitemap.revisit",
                            "crawl.sitemap.news_revisit",
                            "crawl.continuous.max_entry_age",
                            "revisit.site_hints.changefreq",
                            "revisit.site_hints.priority",
                        ],
                        "settings": {
                            "crawl": {
                                "continuous": {
                                    "enabled": false,
                                    "max_entry_age": 60_000
                                },
                                "sitemap": {
                                    "revisit": { "kind": "never" },
                                    "news_revisit": { "kind": "never" }
                                }
                            },
                            "revisit": {
                                "site_hints": {
                                    "changefreq": true,
                                    "priority": true
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "sitemap-standing-run",
                        "seeds": [
                            {
                                "sitemap": "https://news.test/news.xml",
                                "rules": [{ "pattern": "**", "label": "article" }]
                            }
                        ],
                        "settings": {
                            "crawl": {
                                "continuous": {
                                    "enabled": true,
                                    "max_entry_age": 2_592_000_000_u64
                                },
                                "sitemap": {
                                    "read_lastmod": true,
                                    "news_revisit": {
                                        "kind": "adaptive",
                                        "initial": 10_000,
                                        "min": 5_000,
                                        "max": 60_000
                                    }
                                }
                            },
                            "revisit": {
                                "site_hints": {
                                    "changefreq": true,
                                    "priority": true
                                }
                            }
                        },
                        "labels": {
                            "article": {
                                "settings": {
                                    "revisit": {
                                        "policy": {
                                            "kind": "adaptive",
                                            "initial": 86_400_000,
                                            "min": 3_600_000,
                                            "max": 2_592_000_000_u64
                                        }
                                    }
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ = progress_matching(
                client,
                "sitemap-standing-run",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;
            // Advance past news_revisit's 10s initial interval so the news sitemap is re-read
            // and discovers `/second`.
            advance(Duration::from_secs(12)).await;
            let _ = progress_matching(
                client,
                "sitemap-standing-run",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "sitemap-standing-run" }),
                    &mut handler,
                )
                .await;
            (explained_batch, report)
        },
    )
    .0;

    for setting in explained_batch["result"]["settings"].as_array().unwrap() {
        assert_eq!(
            setting["yields_to"]["key"], "crawl.continuous.enabled",
            "{setting}"
        );
    }
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert!(
        sitemap_reads.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "news sitemap must be re-read as a standing source"
    );
    let map = page_hits.lock().unwrap();
    assert!(
        map.contains_key("/first"),
        "fresh entry must be fetched: {map:?}"
    );
    assert!(
        map.contains_key("/second"),
        "new entry added on second sitemap read must be fetched: {map:?}"
    );
    assert!(
        !map.contains_key("/ancient"),
        "entry older than max_entry_age must not be admitted: {map:?}"
    );
}

/// Issue #1860: `run.report_so_far` answers `RunReportSoFar` while a
/// Continuous crawl runs (no Verdict, no Completeness, with Freshness),
/// `run.report_so_far` refuses a batch Run with `run_not_continuous`,
/// the end's `run.report` carries `freshness` on a Continuous crawl, and
/// `run.report` on a batch Run keeps its shape (no `freshness`) and waits
/// for the Run to end.
/// Covers: `operation:run.report_so_far`, `error:run_not_continuous`
#[test]
fn report_so_far_answers_live_continuous_crawl_with_freshness_and_refuses_batch() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let env = TestEnv::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = Arc::clone(&hits);
    let site = Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            if hop.url.path() == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            if hop.url.path() == "/batch" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/html".to_owned())],
                    "<html><body>batch</body></html>".to_owned(),
                );
            }
            let n = hits_for_server.fetch_add(1, Ordering::SeqCst);
            let body = if n == 0 || n == 1 {
                "<html><head><title>v1</title></head><body><h1>v1</h1></body></html>"
            } else {
                "<html><head><title>v2</title></head><body><h1>v2</h1></body></html>"
            };
            (
                200,
                vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                body.to_owned(),
            )
        }),
    });
    let engine = engine_with_site(Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (so_far_live, ended_continuous, batch_refusal, batch_report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. Start a Continuous crawl.
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "cont-report-so-far",
                        "seeds": [{ "url": "https://fresh.test/page", "label": "default" }],
                        "labels": { "default": {} },
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "revisit": {
                                "policy": { "kind": "every", "interval": 10_000 },
                                "change_check": "signature"
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");

            // First visit completes -> idle.
            let _ = progress_matching(
                client,
                "cont-report-so-far",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Advance for 1 unchanged revisit, then 1 changed revisit.
            advance(Duration::from_secs(12)).await;
            let _ = progress_matching(
                client,
                "cont-report-so-far",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;
            advance(Duration::from_secs(12)).await;
            let _ = progress_matching(
                client,
                "cont-report-so-far",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Read report_so_far while still running!
            let so_far_live = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "cont-report-so-far" }),
                    &mut handler,
                )
                .await;

            // Finish the continuous crawl and read its final run.report.
            let ended_continuous = client
                .call(
                    "run.finish",
                    json!({ "run_id": "cont-report-so-far" }),
                    &mut handler,
                )
                .await;

            // 2. Start a batch crawl (with keep_alive so it stays live until finish).
            let batch_started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "batch-report-check",
                        "seeds": [{ "url": "https://fresh.test/batch", "label": "default" }],
                        "labels": { "default": {} },
                        "settings": { "crawl": { "keep_alive": true } }
                    }),
                    &mut handler,
                )
                .await;
            assert!(
                batch_started["result"].is_object(),
                "batch start failed: {batch_started}"
            );
            let _ = progress_matching(
                client,
                "batch-report-check",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Calling run.report_so_far on a batch crawl fails with run_not_continuous.
            let batch_refusal = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "batch-report-check" }),
                    &mut handler,
                )
                .await;

            // Finish the batch crawl and read run.report (shape unchanged: no freshness, has verdict & completeness).
            let _ = client
                .call(
                    "run.finish",
                    json!({ "run_id": "batch-report-check" }),
                    &mut handler,
                )
                .await;
            let batch_report = client
                .call(
                    "run.report",
                    json!({ "run_id": "batch-report-check" }),
                    &mut handler,
                )
                .await;

            (so_far_live, ended_continuous, batch_refusal, batch_report)
        },
    )
    .0;

    // 1. Live report_so_far assertions:
    let live = &so_far_live["result"];
    assert_eq!(live["lifecycle"], "running", "{so_far_live}");
    assert!(live.get("verdict").is_none(), "no verdict: {so_far_live}");
    assert!(
        live.get("completeness").is_none(),
        "no completeness: {so_far_live}"
    );
    assert!(live.get("ended_at").is_none(), "no ended_at: {so_far_live}");
    assert!(live["usage"].is_object(), "has usage: {so_far_live}");
    assert!(
        live["learned_rules"].is_array(),
        "has learned_rules: {so_far_live}"
    );
    let live_freshness = &live["freshness"];
    assert!(
        live_freshness.is_object(),
        "live report_so_far must include freshness: {so_far_live}"
    );
    assert_eq!(live_freshness["unchanged"], 1, "{live_freshness}");
    assert_eq!(live_freshness["changed"], 1, "{live_freshness}");
    assert_eq!(live_freshness["gone"], 0, "{live_freshness}");
    assert_eq!(
        live_freshness["domains"].as_array().map(Vec::len),
        Some(1),
        "{live_freshness}"
    );

    // 2. End's Run report carries freshness too:
    let ended = &ended_continuous["result"];
    assert_eq!(ended["lifecycle"], "finished", "{ended_continuous}");
    assert!(
        ended["freshness"].is_object(),
        "ended continuous report must include freshness: {ended_continuous}"
    );
    assert_eq!(ended["freshness"]["unchanged"], 1, "{ended}");
    assert_eq!(ended["freshness"]["changed"], 1, "{ended}");

    // 3. Batch refusal:
    assert_eq!(
        batch_refusal["error"]["data"]["code"], "run_not_continuous",
        "{batch_refusal}"
    );
    assert_eq!(
        batch_refusal["error"]["data"]["retryable"], false,
        "{batch_refusal}"
    );

    // 4. Batch run.report keeps its shape (verdict & completeness present, no freshness):
    let batch = &batch_report["result"];
    assert_eq!(batch["lifecycle"], "finished", "{batch_report}");
    assert_eq!(batch["verdict"], "verified", "{batch_report}");
    assert_eq!(batch["completeness"], "complete", "{batch_report}");
    assert!(
        batch.get("freshness").is_none(),
        "batch Run report must not carry freshness: {batch_report}"
    );
}

/// Growth bounds for Continuous crawls (issue 1867, ADR 0139):
/// - `crawl.continuous.retention`, `crawl.continuous.merged_kept`, and
///   `crawl.continuous.forget_after` yield to `crawl.continuous.enabled = false`
///   on batch crawls.
/// - A Continuous crawl with no Sink emits `continuous_no_sink` and keeps its
///   Records in the run file; `outcomes` keeps only the latest per URL while
///   counters stay accurate.
/// - `crawl.continuous.forget_after` forgets an identity not seen for that long,
///   so adding its URL again admits it as new instead of `duplicate`.
///
/// Covers: `setting:crawl.continuous.retention`, `setting:crawl.continuous.merged_kept`, `setting:crawl.continuous.forget_after`
#[test]
fn continuous_growth_no_sink_warning_latest_outcomes_and_forget_after() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::time::advance;

    let env = TestEnv::new();
    let visits = Arc::new(AtomicU32::new(0));
    let visits_http = Arc::clone(&visits);

    let site = Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            if hop.url.path() == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            let n = visits_http.fetch_add(1, Ordering::SeqCst) + 1;
            let body = if hop.url.path().contains("/changing") {
                format!("<html><body><p>version-{n}</p></body></html>")
            } else {
                format!("<html><body><p>article-{n}</p></body></html>")
            };
            (
                200,
                vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                body,
            )
        }),
    });
    let engine = engine_with_site(Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (explained, no_sink_report, outcomes_rows, dup_before, added_after) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. Batch crawl marks all 3 growth settings inactive via config.explain.
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "settings": {
                            "crawl": {
                                "continuous": {
                                    "enabled": false,
                                    "retention": 86_400_000,
                                    "merged_kept": 50,
                                    "forget_after": 3_600_000
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;

            // 2. Continuous crawl with no Sink + 3 visits of /changing:
            //    emits continuous_no_sink and keeps only latest outcome row per URL.
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "cont-growth-1",
                        "seeds": [seed("https://growth.test/changing")],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": {
                                "continuous": {
                                    "enabled": true,
                                    "retention": 60_000,
                                    "merged_kept": 2
                                }
                            },
                            "revisit": {
                                "policy": { "kind": "every", "interval": 10_000 },
                                "change_check": "signature"
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");

            let _ = progress_matching(
                client,
                "cont-growth-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;
            for _ in 0..2 {
                advance(Duration::from_secs(12)).await;
                let _ = progress_matching(
                    client,
                    "cont-growth-1",
                    |p| p["idle"] == json!(true),
                    &mut handler,
                )
                .await;
            }
            let no_sink_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "cont-growth-1" }),
                    &mut handler,
                )
                .await;
            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "cont-growth-1" }),
                    &mut handler,
                )
                .await;
            let outcomes_rows = outcomes["result"]["outcomes"]
                .as_array()
                .map_or(0, Vec::len);

            // 3. Continuous crawl with forget_after: 15s and revisit.policy: never:
            //    duplicate before 15s, admitted as new after 20s.
            let started2 = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "cont-forget-1",
                        "seeds": [seed("https://forget.test/article")],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": {
                                "continuous": {
                                    "enabled": true,
                                    "forget_after": 15_000
                                }
                            },
                            "revisit": { "policy": { "kind": "never" } }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started2["result"].is_object(), "start2 failed: {started2}");
            let _ = progress_matching(
                client,
                "cont-forget-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Immediately re-seeding is a duplicate.
            let dup_before = client
                .call(
                    "run.add_seed",
                    json!({
                        "run_id": "cont-forget-1",
                        "seed": seed("https://forget.test/article")
                    }),
                    &mut handler,
                )
                .await;

            // Advance past forget_after (15s) -> identity is forgotten, re-seeding adds it as new.
            advance(Duration::from_secs(20)).await;
            let added_after = client
                .call(
                    "run.add_seed",
                    json!({
                        "run_id": "cont-forget-1",
                        "seed": seed("https://forget.test/article")
                    }),
                    &mut handler,
                )
                .await;

            let _ = client
                .call(
                    "run.finish",
                    json!({ "run_id": "cont-forget-1" }),
                    &mut handler,
                )
                .await;
            (
                explained,
                no_sink_report,
                outcomes_rows,
                dup_before,
                added_after,
            )
        },
    )
    .0;

    // 1. Batch crawl yields_to checks.
    let settings = explained["result"]["settings"]
        .as_array()
        .expect("config.explain settings");
    for key in [
        "crawl.continuous.retention",
        "crawl.continuous.merged_kept",
        "crawl.continuous.forget_after",
    ] {
        let entry = settings
            .iter()
            .find(|s| s["key"] == key)
            .unwrap_or_else(|| panic!("missing {key} in config.explain"));
        assert_eq!(
            entry["yields_to"]["key"], "crawl.continuous.enabled",
            "expected {key} to yield to crawl.continuous.enabled: {entry}"
        );
    }

    // 2. No-Sink warning + latest outcome per URL + freshness counters.
    let warnings = no_sink_report["result"]["warnings"]
        .as_array()
        .expect("report warnings");
    assert!(
        warnings.iter().any(|w| w["code"] == "continuous_no_sink"),
        "expected continuous_no_sink warning: {warnings:?}"
    );
    assert_eq!(
        outcomes_rows, 1,
        "outcomes should keep only the latest row per URL after 3 visits"
    );
    assert_eq!(
        no_sink_report["result"]["freshness"]["changed"], 2,
        "freshness should still count both changed revisits: {no_sink_report}"
    );

    // 3. forget_after: duplicate before, added after.
    assert_eq!(
        dup_before["result"]["kind"], "not_added",
        "before forget_after, re-seeding must be duplicate: {dup_before}"
    );
    assert_eq!(
        dup_before["result"]["reason"], "duplicate",
        "before forget_after, reason must be duplicate: {dup_before}"
    );
    assert_eq!(
        added_after["result"]["kind"], "added",
        "after forget_after, re-seeding must add as new: {added_after}"
    );
}

/// Per-host `<lastmod>` trust learning, stamped-sitemap `lastmod_generated`,
/// `news:publication_date` direct bring-forward + false-claim counting, and
/// `config.explain` yielding on batch crawls (issue 1855, ADR 0139, spec #1836).
///
/// Covers: `setting:revisit.site_hints.lastmod`, `setting:crawl.sitemap.lastmod_trust.min_claims`, `setting:crawl.sitemap.lastmod_trust.min_precision`, `setting:crawl.sitemap.lastmod_trust.window`
#[test]
fn lastmod_trust_honest_half_right_stamped_and_news_claims() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::time::advance;

    let env = TestEnv::new();
    let round = Arc::new(AtomicU32::new(0));
    let round_http = Arc::clone(&round);
    let honest_early_visits = Arc::new(AtomicU32::new(0));
    let honest_early_http = Arc::clone(&honest_early_visits);
    let half_early_visits = Arc::new(AtomicU32::new(0));
    let half_early_http = Arc::clone(&half_early_visits);

    let site = Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let host = hop.url.host_str().unwrap_or("");
            let path = hop.url.path();
            if path == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            let r = round_http.load(Ordering::SeqCst);
            if path == "/sitemap.xml" {
                let body = match host {
                    "honest.test" => {
                        let ts = format!("2026-01-05T{:02}:00:00Z", 9 + r);
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
                             <url><loc>https://honest.test/p1</loc><lastmod>{ts}</lastmod></url>\
                             <url><loc>https://honest.test/p2</loc><lastmod>{ts}</lastmod></url>\
                             </urlset>"
                        )
                    }
                    "half.test" => {
                        let ts = format!("2026-01-05T{:02}:00:00Z", 9 + r);
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
                             <url><loc>https://half.test/p1</loc><lastmod>{ts}</lastmod></url>\
                             <url><loc>https://half.test/p2</loc><lastmod>{ts}</lastmod></url>\
                             </urlset>"
                        )
                    }
                    "stamped.test" => {
                        use std::fmt::Write as _;
                        let mut xml = String::from(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">",
                        );
                        for i in 1..=10 {
                            let _ = write!(
                                xml,
                                "<url><loc>https://stamped.test/p{i}</loc><lastmod>2026-01-05T10:00:00Z</lastmod></url>"
                            );
                        }
                        xml.push_str("</urlset>");
                        xml
                    }
                    "news.test" => {
                        let ts = format!("2026-01-05T{:02}:00:00Z", 9 + r);
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\" \
                                     xmlns:news=\"http://www.google.com/schemas/sitemap-news/0.9\">\
                             <url><loc>https://news.test/story</loc>\
                             <news:news><news:publication_date>{ts}</news:publication_date></news:news></url>\
                             </urlset>"
                        )
                    }
                    _ => String::new(),
                };
                return (
                    200,
                    vec![("content-type".to_owned(), "application/xml".to_owned())],
                    body,
                );
            }
            // Page responses:
            // - honest.test/p1 & p2 always change each round
            // - half.test/p1 changes each round, half.test/p2 never changes (50% precision)
            // - news.test/story never changes (produces a news false claim when brought forward)
            if host == "honest.test" && r >= 2 {
                honest_early_http.fetch_add(1, Ordering::SeqCst);
            }
            if host == "half.test" && r >= 2 {
                half_early_http.fetch_add(1, Ordering::SeqCst);
            }
            let body = match (host, path) {
                ("honest.test", _) | ("half.test", "/p1") => {
                    format!("<html><body><p>{host}{path}-r{r}</p></body></html>")
                }
                _ => format!("<html><body><p>{host}{path}-static</p></body></html>"),
            };
            (
                200,
                vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                body,
            )
        }),
    });
    let engine = engine_with_site(Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (explained, report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. Batch crawl marks all 4 settings inactive via config.explain.
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": false },
                                "sitemap": {
                                    "lastmod_trust": {
                                        "min_claims": 10,
                                        "min_precision": 0.9,
                                        "window": 20
                                    }
                                }
                            },
                            "revisit": {
                                "site_hints": { "lastmod": "learned" }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;

            // 2. Continuous crawl with min_claims = 2, min_precision = 0.9, window = 4:
            //    - sitemaps re-read every 10s
            //    - pages revisit every 1h (adaptive min = 5s, initial = 3_600_000, max = 3_600_000)
            //      wait: first 2 claims need to be judged on natural revisit, so use initial = 25s
            //      for round 1? Even simpler: every 30s for pages, min = 5s (adaptive initial 30s,
            //      min 5s, max 30s) -> after 2 claims judged at 30s, honest.test earns trust!
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "lastmod-trust-1",
                        "seeds": [
                            { "sitemap": "https://honest.test/sitemap.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "sitemap": "https://half.test/sitemap.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "sitemap": "https://stamped.test/sitemap.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "sitemap": "https://news.test/sitemap.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                        ],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": {
                                            "kind": "adaptive",
                                            "initial": 1_800_000,
                                            "min": 5_000,
                                            "max": 3_600_000
                                        },
                                        "change_check": "signature",
                                        "site_hints": { "lastmod": "learned" }
                                    }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "sitemap": {
                                    "read_lastmod": true,
                                    "revisit": { "kind": "every", "interval": 10_000 },
                                    "news_revisit": { "kind": "every", "interval": 10_000 },
                                    "lastmod_trust": {
                                        "min_claims": 2,
                                        "min_precision": 0.9,
                                        "window": 4
                                    }
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ = progress_matching(
                client,
                "lastmod-trust-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Round 1: sitemaps advance <lastmod> -> opens claims on honest.test (2 pages)
            // and half.test (2 pages), and brings news.test/story forward immediately!
            round.store(1, Ordering::SeqCst);
            advance(Duration::from_secs(12)).await;
            let _ = progress_matching(
                client,
                "lastmod-trust-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Advance 31 minutes so honest.test and half.test natural revisits run and judge
            // their 2 open claims each (honest.test: 2/2 -> trusted; half.test: 1/2 -> untrusted).
            advance(Duration::from_mins(31)).await;
            let _ = progress_matching(
                client,
                "lastmod-trust-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Round 2: sitemaps advance <lastmod> again; advance ONLY 15s (well under the 15-30m
            // adaptive interval!) -> honest.test IS visited early, half.test is NOT!
            round.store(2, Ordering::SeqCst);
            advance(Duration::from_secs(15)).await;
            let _ = progress_matching(
                client,
                "lastmod-trust-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            let report = client
                .call("run.finish", json!({ "run_id": "lastmod-trust-1" }), &mut handler)
                .await;
            (explained, report)
        },
    )
    .0;

    // 1. Batch crawl yields_to checks for all 4 settings.
    let settings = explained["result"]["settings"]
        .as_array()
        .expect("config.explain settings");
    for key in [
        "revisit.site_hints.lastmod",
        "crawl.sitemap.lastmod_trust.min_claims",
        "crawl.sitemap.lastmod_trust.min_precision",
        "crawl.sitemap.lastmod_trust.window",
    ] {
        let entry = settings
            .iter()
            .find(|s| s["key"] == key)
            .unwrap_or_else(|| panic!("missing {key} in config.explain"));
        assert_eq!(
            entry["yields_to"]["key"], "crawl.continuous.enabled",
            "expected {key} to yield to crawl.continuous.enabled: {entry}"
        );
    }

    // 2. Stamped sitemap warning.
    let warnings = report["result"]["warnings"]
        .as_array()
        .expect("report warnings");
    assert!(
        warnings.iter().any(|w| w["code"] == "lastmod_generated"),
        "expected lastmod_generated warning for stamped.test: {warnings:?}"
    );

    // 3. Honest host earned trust & was visited early; half-right was NOT.
    let freshness = &report["result"]["freshness"];
    let trusted: Vec<&str> = freshness["trusted_lastmod_hosts"]
        .as_array()
        .expect("trusted_lastmod_hosts")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        trusted,
        vec!["honest.test"],
        "only honest.test should be trusted: {freshness}"
    );
    assert!(
        honest_early_visits.load(Ordering::SeqCst) >= 2,
        "honest.test should have been visited early on round 2: got {}",
        honest_early_visits.load(Ordering::SeqCst)
    );
    assert_eq!(
        half_early_visits.load(Ordering::SeqCst),
        0,
        "half.test must not be visited early while untrusted"
    );

    // 4. news:publication_date false claim was counted for news.test.
    assert!(
        freshness["news_false_claims"]["news.test"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "expected news_false_claims for news.test: {freshness}"
    );
}

/// A Continuous crawl reads syndication feeds under `entry_rate` (clamped by
/// validators and `<ttl>`/`sy:updatePeriod` floors), discovers feeds via
/// `<link rel="alternate">` when `crawl.syndication.discover` is on (default
/// in Continuous crawls, off in batch), and brings a visited URL's revisit
/// forward when a feed entry's update date is later than `last_fetched_at`
/// (ADR 0139; issue 1857).
///
/// Covers: `setting:crawl.syndication.revisit`, `setting:crawl.syndication.discover`, `setting:revisit.site_hints.ttl`, `setting:revisit.site_hints.sy_update_period`
#[test]
fn continuous_crawl_discovers_feeds_reads_by_entry_rate_and_brings_revisits_forward() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let env = TestEnv::new();
    let feed_fetches = Arc::new(AtomicUsize::new(0));
    let article_fetches = Arc::new(AtomicUsize::new(0));
    let ttl_feed_fetches = Arc::new(AtomicUsize::new(0));

    let feed_fetches_s = Arc::clone(&feed_fetches);
    let article_fetches_s = Arc::clone(&article_fetches);
    let ttl_feed_fetches_s = Arc::clone(&ttl_feed_fetches);

    let site = Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |request| {
            let url = request.url.as_str();
            if request.url.path() == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            if url == "https://feeds.test/" {
                return (
                    200,
                    vec![(
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    )],
                    r#"<!doctype html><html><head>
                        <link rel="alternate" type="application/rss+xml" href="/rss.xml">
                    </head><body><h1>Home</h1></body></html>"#
                        .to_owned(),
                );
            }
            if url == "https://feeds.test/rss.xml" {
                let n = feed_fetches_s.fetch_add(1, Ordering::SeqCst) + 1;
                // Generate 1000 recent entries dated near now? No: 1 entry + explicit
                // `min = 5s, max = 30s` or standard `entry_rate` with validators!
                // On fetch 1: article-1 dated 2026-01-01T00:00:00Z.
                // On fetch 2+: article-1 updated to a timestamp > last_fetched_at,
                // bringing article-1's revisit forward well before its 1h policy interval!
                let body = if n == 1 {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Feeds</title>
  <item><link>https://feeds.test/article-1</link><pubDate>Mon, 05 Jan 2026 08:00:00 GMT</pubDate></item>
</channel></rss>"#
                        .to_owned()
                } else {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Feeds</title>
  <item><link>https://feeds.test/article-1</link><pubDate>Mon, 05 Jan 2026 10:00:00 GMT</pubDate></item>
  <item><link>https://feeds.test/article-2</link><pubDate>Mon, 05 Jan 2026 10:00:00 GMT</pubDate></item>
</channel></rss>"#
                        .to_owned()
                };
                return (
                    200,
                    vec![
                        ("content-type".to_owned(), "application/rss+xml".to_owned()),
                        ("etag".to_owned(), format!("\"v{n}\"")),
                    ],
                    body,
                );
            }
            if url == "https://ttl.test/feed.xml" {
                ttl_feed_fetches_s.fetch_add(1, Ordering::SeqCst);
                // <ttl>120</ttl> = 2 hours floor, stronger than the 20s entry_rate max!
                return (
                    200,
                    vec![
                        ("content-type".to_owned(), "application/rss+xml".to_owned()),
                        ("etag".to_owned(), "\"ttl-1\"".to_owned()),
                    ],
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:sy="http://purl.org/rss/1.0/modules/syndication/">
  <channel>
    <title>TTL Feed</title>
    <ttl>120</ttl>
    <sy:updatePeriod>hourly</sy:updatePeriod>
    <item><link>https://ttl.test/p1</link></item>
  </channel>
</rss>"#
                        .to_owned(),
                );
            }
            if url == "https://feeds.test/article-1" {
                let n = article_fetches_s.fetch_add(1, Ordering::SeqCst) + 1;
                return (
                    200,
                    vec![(
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    )],
                    format!(
                        "<html><body><main><h1>Article 1</h1><p>version {n}</p></main></body></html>"
                    ),
                );
            }
            (
                200,
                vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                format!("<html><body><main><h1>{url}</h1></main></body></html>"),
            )
        }),
    });
    let engine = engine_with_site(Arc::clone(&site));
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (explained, batch_report, cont_report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. Batch crawl: config.explain marks syndication revisit & ttl/sy_update_period inactive.
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": false },
                                "syndication": {
                                    "revisit": { "kind": "entry_rate", "min": 900_000, "max": 86_400_000 }
                                }
                            },
                            "revisit": {
                                "site_hints": {
                                    "ttl": true,
                                    "sy_update_period": true
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;

            // 2. Batch crawl with default `crawl.syndication.discover` (off) does NOT discover `/rss.xml`.
            let batch_started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "syndication-batch-off",
                        "seeds": [{ "url": "https://feeds.test/", "label": "page" }],
                        "labels": { "page": {} },
                    }),
                    &mut handler,
                )
                .await;
            assert!(batch_started.get("error").is_none(), "{batch_started}");
            let batch_report = client
                .call(
                    "run.report",
                    json!({ "run_id": "syndication-batch-off" }),
                    &mut handler,
                )
                .await;
            assert_eq!(
                feed_fetches.load(Ordering::SeqCst),
                0,
                "batch crawl must not discover feeds when crawl.syndication.discover is unset"
            );

            // 3. Continuous crawl: discovers `/rss.xml`, re-reads it under `entry_rate`
            //    (with max=10s), brings `article-1` forward via its updated pubDate, and
            //    respects `<ttl>120</ttl>` floor on `ttl.test/feed.xml` (so it is NOT re-read within 30s).
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "syndication-continuous-1",
                        "seeds": [
                            { "url": "https://feeds.test/", "label": "page" },
                            { "syndication": "https://ttl.test/feed.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                        ],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": {
                                            "kind": "adaptive",
                                            "initial": 3_600_000,
                                            "min": 5_000,
                                            "max": 3_600_000
                                        },
                                        "change_check": "signature"
                                    }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": {
                                    "enabled": true,
                                    "max_entry_age": null
                                },
                                "syndication": {
                                    "revisit": { "kind": "entry_rate", "min": 5_000, "max": 10_000 },
                                    "discover": true
                                }
                            },
                            "revisit": {
                                "site_hints": {
                                    "ttl": true,
                                    "sy_update_period": true
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started.get("error").is_none(), "{started}");

            // Wait until initial crawl + discovered feed read settles idle.
            let _ = progress_matching(
                client,
                "syndication-continuous-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Advance 12s: `/rss.xml` is re-read at t=10s (bringing `article-1` forward
            // to t=10s + 5s = t=15s, well before its 1h initial interval!).
            advance(Duration::from_secs(12)).await;
            let _ = progress_matching(
                client,
                "syndication-continuous-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Advance another 10s so the brought-forward revisit of `article-1` runs.
            // Meanwhile `ttl.test/feed.xml` has `<ttl>120</ttl>` (2h floor) so it is fetched only once!
            advance(Duration::from_secs(10)).await;
            let _ = progress_matching(
                client,
                "syndication-continuous-1",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            let cont_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "syndication-continuous-1" }),
                    &mut handler,
                )
                .await;
            (explained, batch_report, cont_report)
        },
    )
    .0;

    // Verify yields_to on batch crawl.
    let settings = explained["result"]["settings"]
        .as_array()
        .expect("config.explain settings");
    for key in [
        "crawl.syndication.revisit",
        "revisit.site_hints.ttl",
        "revisit.site_hints.sy_update_period",
    ] {
        let entry = settings
            .iter()
            .find(|s| s["key"] == key)
            .unwrap_or_else(|| panic!("missing {key} in config.explain"));
        assert_eq!(
            entry["yields_to"]["key"], "crawl.continuous.enabled",
            "expected {key} to yield to crawl.continuous.enabled: {entry}"
        );
    }

    assert!(
        batch_report["result"]["sources"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        feed_fetches.load(Ordering::SeqCst) >= 2,
        "discovered feed should have been fetched and re-read under entry_rate: got {}",
        feed_fetches.load(Ordering::SeqCst)
    );
    assert!(
        article_fetches.load(Ordering::SeqCst) >= 2,
        "article-1 should have been brought forward by updated pubDate before its 1h interval: got {}",
        article_fetches.load(Ordering::SeqCst)
    );
    assert_eq!(
        ttl_feed_fetches.load(Ordering::SeqCst),
        1,
        "<ttl>120</ttl> floor must prevent re-reading ttl.test/feed.xml within 25s"
    );
    let sources = cont_report["result"]["sources"]
        .as_array()
        .expect("continuous report sources");
    assert!(
        sources
            .iter()
            .any(|s| s["url"] == "https://feeds.test/rss.xml"),
        "discovered feed must appear in report.sources: {sources:?}"
    );
}

/// `news`, `monitoring`, and `archive` presets unfold through `config.explain`,
/// reject unknown preset names with `setting_invalid`, and each template Recipe
/// under `recipes/` validates and runs end to end (issue 1875, ADR 0139).
///
/// Covers: `setting:crawl.continuous.preset`, `operation:config.explain`
#[test]
fn continuous_presets_and_template_recipes_run_end_to_end() {
    use goodfetch_engine::recipe;
    use goodfetch_engine::settings::Recipe;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::declaration::CrawlDeclaration;

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    // 1. Validate every template Recipe package, its manifest settings, and its CrawlDeclaration.
    let mut declarations = Vec::new();
    for preset in ["news", "monitoring", "archive"] {
        let dir = repo_root.join("recipes").join(preset);
        let pkg = recipe::package(&dir)
            .unwrap_or_else(|err| panic!("template Recipe `{preset}` must be valid: {err:?}"));
        assert_eq!(pkg.manifest.name, preset);
        assert_eq!(pkg.manifest.product, Product::Foxhound);
        Recipe::read(&pkg.manifest, Product::Foxhound)
            .unwrap_or_else(|err| panic!("template Recipe `{preset}` settings invalid: {err:?}"));
        let decl_text = std::fs::read_to_string(dir.join(pkg.manifest.entry.path()))
            .unwrap_or_else(|err| panic!("reading `{preset}` crawl.json: {err}"));
        let decl: CrawlDeclaration = serde_json::from_str(&decl_text)
            .unwrap_or_else(|err| panic!("parsing `{preset}` CrawlDeclaration: {err}"));
        declarations.push((preset, pkg.manifest.settings, decl));
    }

    let env = TestEnv::new();
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    let (explained_news, explained_batch, unknown_err, reports) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let explained_news = client
                .call(
                    "config.explain",
                    json!({
                        "settings": {
                            "crawl": { "continuous": { "enabled": true, "preset": "news" } }
                        }
                    }),
                    &mut handler,
                )
                .await;

            let explained_batch = client
                .call(
                    "config.explain",
                    json!({
                        "settings": {
                            "crawl": { "continuous": { "enabled": false, "preset": "news" } }
                        }
                    }),
                    &mut handler,
                )
                .await;

            let unknown_err = client
                .call(
                    "crawl.start",
                    json!({
                        "seeds": [seed("https://shop.test/a")],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "continuous": { "enabled": true, "preset": "does_not_exist" } }
                        }
                    }),
                    &mut handler,
                )
                .await;

            let mut reports = Vec::new();
            for (preset, mut recipe_settings, decl) in declarations {
                let first_label = decl.labels[0].name.clone();
                // ADR 0080: `timeout.run` lives at the recipe/connection layer and is passed
                // to `crawl.start` via its top-level `timeout` parameter rather than `settings`.
                let run_timeout = recipe_settings
                    .get_mut("timeout")
                    .and_then(Value::as_object_mut)
                    .and_then(|timeout| timeout.remove("run"));
                let mut start_params = json!({
                    "seeds": [{ "url": "https://shop.test/a", "label": first_label }],
                    "datasets": [],
                    "declaration": decl,
                    "settings": recipe_settings,
                });
                if let Some(timeout_ms) = run_timeout {
                    start_params["timeout"] = timeout_ms;
                }
                let started = client.call("crawl.start", start_params, &mut handler).await;
                let run_id = started["result"]["run_id"]
                    .as_str()
                    .unwrap_or_else(|| panic!("preset `{preset}` start failed: {started}"))
                    .to_owned();
                let finished = client
                    .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                    .await;
                assert!(
                    finished.get("error").is_none(),
                    "preset `{preset}` finish failed: {finished}"
                );
                let report = client
                    .call("run.report", json!({ "run_id": run_id }), &mut handler)
                    .await;
                reports.push((preset, report));
            }

            (explained_news, explained_batch, unknown_err, reports)
        },
    );

    let news_settings = explained_news["result"]["settings"]
        .as_array()
        .expect("config.explain settings");
    let revisit_policy = news_settings
        .iter()
        .find(|s| s["key"] == "revisit.policy")
        .expect("revisit.policy in explain");
    assert_eq!(revisit_policy["value"], json!({ "kind": "never" }));
    assert_eq!(
        revisit_policy["preset"],
        json!({ "key": "crawl.continuous.preset", "value": "news" })
    );

    let batch_preset = explained_batch["result"]["settings"]
        .as_array()
        .expect("batch config.explain settings")
        .iter()
        .find(|s| s["key"] == "crawl.continuous.preset")
        .expect("crawl.continuous.preset in explain");
    assert_eq!(batch_preset["yields_to"]["key"], "crawl.continuous.enabled");

    assert_eq!(unknown_err["error"]["data"]["code"], "setting_invalid");

    for (preset, report) in reports {
        assert_eq!(
            report["result"]["lifecycle"], "finished",
            "template Recipe `{preset}` should finish cleanly: {report}"
        );
    }
}

/// `WebSub` end-to-end test: `on` without public URL fails with
/// `websub_listener_required` (not retryable); `auto` without public URL starts
/// with `websub_listener_unavailable`; `config.explain` yields on batch crawls;
/// private hub is refused with `websub_private_hub`; public hub is discovered
/// via `Link: rel="hub"` header before `<link rel="hub">`, subscribed with a
/// per-subscription secret, verified by `hub.challenge`, ignores bad
/// `X-Hub-Signature` with 2xx + warning, rejects unsigned deliveries, and
/// brings the source's next read forward on a valid push (issue 1880).
///
/// Covers: `row:CO-102`, `setting:crawl.syndication.websub.mode`, `setting:crawl.syndication.websub.poll_factor`, `setting:http_listener.public_url`, `error:websub_listener_required`, `operation:config.explain`
#[test]
fn websub_refuses_without_listener_warns_on_auto_and_brings_source_forward_on_push() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    let env_no_listener = TestEnv::new();
    let mut handler = |_: &Value| Reply::Records(Vec::new());

    // Part A: without `http_listener.public_url`:
    //   - `mode: on` refuses with `websub_listener_required` (retryable: false)
    //   - `mode: auto` starts with `websub_listener_unavailable` warning
    //   - `config.explain` marks both WebSub settings inactive on batch crawl.
    let (on_err, auto_report, explained) = crawl(
        || dependencies(&env_no_listener, RunStateOptions::default()),
        async |client| {
            let explained = client
                .call(
                    "config.explain",
                    json!({
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": false },
                                "syndication": {
                                    "websub": { "mode": "auto", "poll_factor": 12 }
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;

            let on_err = client
                .call(
                    "crawl.start",
                    json!({
                        "seeds": [seed("https://shop.test/a")],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "syndication": { "websub": { "mode": "on" } }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;

            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "websub-auto-warn",
                        "seeds": [seed("https://shop.test/a")],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "syndication": { "websub": { "mode": "auto" } }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started.get("error").is_none(), "{started}");
            let _ = client
                .call(
                    "run.finish",
                    json!({ "run_id": "websub-auto-warn" }),
                    &mut handler,
                )
                .await;
            let auto_report = client
                .call(
                    "run.report",
                    json!({ "run_id": "websub-auto-warn" }),
                    &mut handler,
                )
                .await;
            (on_err, auto_report, explained)
        },
    );

    assert_eq!(on_err["error"]["data"]["code"], "websub_listener_required");
    assert_eq!(on_err["error"]["data"]["retryable"], false);
    let auto_warnings = auto_report["result"]["warnings"]
        .as_array()
        .expect("auto warnings");
    assert!(
        auto_warnings
            .iter()
            .any(|w| w["code"] == "websub_listener_unavailable"),
        "expected websub_listener_unavailable warning: {auto_warnings:?}"
    );
    let explained_settings = explained["result"]["settings"]
        .as_array()
        .expect("explained settings");
    for key in [
        "crawl.syndication.websub.mode",
        "crawl.syndication.websub.poll_factor",
    ] {
        let entry = explained_settings
            .iter()
            .find(|s| s["key"] == key)
            .unwrap_or_else(|| panic!("missing {key}"));
        assert_eq!(entry["yields_to"]["key"], "crawl.continuous.enabled");
    }

    // Part B: with `http_listener.public_url` set in user configuration:
    //   - private hub (`http://127.0.0.1:9999/hub`) is refused with `websub_private_hub` warning
    //   - public hub (`https://hub.example/push` in `Link` header) receives POST subscribe
    //   - verifying via `hub.challenge` marks subscription verified
    //   - unsigned push is rejected (400), bad signature is ignored + 2xx + warning,
    //     valid signed push brings the source's next read forward before its 24h interval!
    let env = TestEnv::new();
    let feed_fetches = Arc::new(AtomicU32::new(0));
    let ff = Arc::clone(&feed_fetches);
    let (site, mut subscriptions) = site_with_hub(move |hop| {
        let url = hop.url.as_str();
        if url == "https://private-hub.test/feed.xml" {
            return (
                    200,
                    vec![
                        ("content-type".to_owned(), "application/atom+xml".to_owned()),
                        ("link".to_owned(), "<http://127.0.0.1:9999/hub>; rel=\"hub\"".to_owned()),
                    ],
                    r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><entry><link href="https://private-hub.test/p1"/></entry></feed>"#.to_owned(),
                );
        }
        if url == "https://pub.test/feed.xml" {
            let n = ff.fetch_add(1, Ordering::SeqCst) + 1;
            let extra = if n >= 2 {
                r#"<entry><link href="https://pub.test/a2"/></entry>"#
            } else {
                ""
            };
            return (
                200,
                vec![
                    ("content-type".to_owned(), "application/atom+xml".to_owned()),
                    (
                        "link".to_owned(),
                        "<https://hub.example/push>; rel=\"hub\"".to_owned(),
                    ),
                ],
                format!(
                    r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><link rel="hub" href="https://doc-hub.example/ignored"/><entry><link href="https://pub.test/a1"/></entry>{extra}</feed>"#
                ),
            );
        }
        (
            200,
            vec![("content-type".to_owned(), "text/html".to_owned())],
            format!("<html><body><h1>{url}</h1></body></html>"),
        )
    });
    let engine = engine_with_site(site);
    let (report,) = super::crawl_on(
        &engine,
        || listener_dependencies(&env),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "websub-live",
                        "seeds": [
                            { "syndication": "https://private-hub.test/feed.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                            { "syndication": "https://pub.test/feed.xml", "rules": [{ "pattern": "**", "label": "page" }] },
                        ],
                        "labels": {
                            "page": { "settings": { "revisit": { "policy": { "kind": "never" } } } }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "syndication": {
                                    "revisit": { "kind": "every", "interval": 86_400_000 },
                                    "websub": { "mode": "on", "poll_factor": 12 }
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started.get("error").is_none(), "{started}");

            let _ = progress_matching(
                client,
                "websub-live",
                |p| p["idle"].as_bool() == Some(true),
                &mut handler,
            )
            .await;
            let form = subscription(&mut subscriptions, HUB).await;
            assert_eq!(feed_fetches.load(Ordering::SeqCst), 1);
            assert_eq!(form.get("hub.mode").map(String::as_str), Some("subscribe"));
            assert_eq!(
                form.get("hub.topic").map(String::as_str),
                Some("https://pub.test/feed.xml")
            );
            let callback = form.get("hub.callback").expect("hub.callback");
            let sub_id = callback
                .strip_prefix("https://crawler.example/v1/websub/")
                .expect("callback path");
            let secret = form.get("hub.secret").expect("hub.secret");
            assert!(secret.len() >= 32);

            // Simulate hub verification GET (hub.challenge).
            let registry = engine.websub();
            let verify_q = format!(
                "hub.mode=subscribe&hub.topic={}&hub.challenge=tok-99&hub.lease_seconds=3600",
                goodfetch_engine::websub::encode_query_value("https://pub.test/feed.xml")
            );
            let (verify_status, verify_body) =
                goodfetch_engine::websub::handle_get_challenge(registry, sub_id, &verify_q);
            assert_eq!(verify_status, 200);
            assert_eq!(verify_body, "tok-99");

            // Unsigned push -> rejected 400.
            let unsigned =
                goodfetch_engine::websub::handle_post_delivery(registry, sub_id, None, b"<feed/>");
            assert_eq!(unsigned, 400);

            // Bad signature -> ignored + 2xx + deduplicated warning (sending twice warns once).
            for _ in 0..2 {
                let bad = goodfetch_engine::websub::handle_post_delivery(
                    registry,
                    sub_id,
                    Some("sha256=deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
                    b"<feed/>",
                );
                assert!((200..300).contains(&bad));
            }

            // Valid signed push -> brings source's next read forward before its 24h interval!
            let payload = b"<feed>stub</feed>";
            let sig = goodfetch_engine::websub::sign_sha256(secret, payload);
            let before_push = tokio::time::Instant::now();
            let good = goodfetch_engine::websub::handle_post_delivery(
                registry,
                sub_id,
                Some(&sig),
                payload,
            );
            assert!((200..300).contains(&good));

            let _ = progress_matching(
                client,
                "websub-live",
                |p| p["idle"].as_bool() == Some(true) && feed_fetches.load(Ordering::SeqCst) >= 2,
                &mut handler,
            )
            .await;
            assert!(
                before_push.elapsed() < Duration::from_secs(60),
                "verified WebSub push must wake idle crawl promptly, not after 24h: {:?}",
                before_push.elapsed()
            );

            let _ = client
                .call("run.finish", json!({ "run_id": "websub-live" }), &mut handler)
                .await;
            let report = client
                .call("run.report", json!({ "run_id": "websub-live" }), &mut handler)
                .await;
            (report,)
        },
    )
    .0;

    assert!(
        feed_fetches.load(Ordering::SeqCst) >= 2,
        "valid WebSub push must bring source's next read forward"
    );
    let warnings = report["result"]["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().any(|w| w["code"] == "websub_private_hub"),
        "expected websub_private_hub warning: {warnings:?}"
    );
    assert_eq!(
        warnings
            .iter()
            .filter(|w| w["code"] == "websub_bad_signature")
            .count(),
        1,
        "repeated invalid signatures must be deduplicated into one warning: {warnings:?}"
    );
}

/// A Continuous crawl probes its Sinks again every `sink.reprobe_interval`
/// (defaulting to 24 hours), following `crawl.on_sink_failure`: under `stop`,
/// a failing reprobe stops the Run at the next safe point; under `continue`
/// (the default), the Sink is marked `failed` while the Run keeps going
/// (ADR 0139; issue 1864).
///
/// Covers: `setting:sink.reprobe_interval`, `setting:sink.files.rotate_size`, `setting:sink.files.rotate_after`
#[test]
fn continuous_crawl_reprobes_sinks_following_on_sink_failure() {
    let env = TestEnv::new();
    let stop_db = env.folder().join("reprobe-stop.sqlite");
    let continue_db = env.folder().join("reprobe-continue.sqlite");
    let stop_db_str = stop_db.to_string_lossy().into_owned();
    let continue_db_str = continue_db.to_string_lossy().into_owned();

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(|hop| {
            let path = hop.url.path();
            if path == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            (
                200,
                vec![("content-type".to_owned(), "text/html".to_owned())],
                "<html><body>ok</body></html>".to_owned(),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));

    let (explained_batch, stop_report, continue_report_so_far, continue_final) = super::crawl_on(
        &engine,
        || super::Dependencies {
            environment: [
                (
                    std::ffi::OsString::from("SINK_STOP_DB"),
                    std::ffi::OsString::from(&stop_db_str),
                ),
                (
                    std::ffi::OsString::from("SINK_CONTINUE_DB"),
                    std::ffi::OsString::from(&continue_db_str),
                ),
            ]
            .into(),
            ..dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |_: &Value| Reply::Records(vec![json!({ "sku": "A1" })]);

            // 1. Batch crawl: all 3 Continuous Sink settings yield to `crawl.continuous.enabled: false`.
            let explained_batch = client
                .call(
                    "config.explain",
                    json!({
                        "keys": [
                            "sink.reprobe_interval",
                            "sink.files.rotate_size",
                            "sink.files.rotate_after",
                        ],
                        "settings": {
                            "crawl": { "continuous": { "enabled": false } },
                            "sink": {
                                "reprobe_interval": 60_000,
                                "files": { "rotate_size": 1024, "rotate_after": 60_000 },
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;

            // 2. Default 24h reprobe + `crawl.on_sink_failure: "stop"`.
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "reprobe-stop-run",
                        "seeds": [{ "url": "https://reprobe.test/item", "label": "page" }],
                        "datasets": [{ "name": "pages" }],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": { "policy": { "kind": "every", "interval": 172_800_000 } }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "on_sink_failure": "stop",
                            },
                            "sinks": {
                                "warehouse": {
                                    "type": "sqlite",
                                    "datasets": ["pages"],
                                    "destination": "env:SINK_STOP_DB",
                                }
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ = progress_matching(
                client,
                "reprobe-stop-run",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // Corrupt `_goodfetch_deliveries` so the next SQLite probe fails.
            {
                let conn = rusqlite::Connection::open(&stop_db).unwrap();
                conn.execute_batch(
                    "DROP TABLE _goodfetch_deliveries; CREATE TABLE _goodfetch_deliveries (broken INTEGER);",
                )
                .unwrap();
            }

            // At 12h (before the 24h default), the Run is still running.
            advance(Duration::from_hours(12)).await;
            let mid = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "reprobe-stop-run" }),
                    &mut handler,
                )
                .await;
            assert_eq!(
                mid["result"]["lifecycle"], "running",
                "Run must still be running before 24h reprobe: {mid}"
            );

            // At 24h, the reprobe fires, fails, and stops the Run promptly under
            // `on_sink_failure: stop` without waiting for the 48h revisit interval (D2).
            let before_reprobe = tokio::time::Instant::now();
            advance(Duration::from_hours(12) + Duration::from_secs(1)).await;
            let stop_report = client
                .call(
                    "run.report",
                    json!({ "run_id": "reprobe-stop-run" }),
                    &mut handler,
                )
                .await;
            assert!(
                before_reprobe.elapsed() < Duration::from_hours(13),
                "failing reprobe must wake idle crawl at 24h, not 48h revisit: {:?}",
                before_reprobe.elapsed()
            );

            // 3. Custom `sink.reprobe_interval` + `crawl.on_sink_failure: "continue"` (default).
            let started2 = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "reprobe-continue-run",
                        "seeds": [{ "url": "https://reprobe.test/item", "label": "page" }],
                        "datasets": [{ "name": "pages" }],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": { "policy": { "kind": "every", "interval": 172_800_000 } }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "on_sink_failure": "continue",
                            },
                            "sink": { "reprobe_interval": 60_000 },
                            "sinks": {
                                "warehouse": {
                                    "type": "sqlite",
                                    "datasets": ["pages"],
                                    "destination": "env:SINK_CONTINUE_DB",
                                }
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started2["result"].is_object(), "start2 failed: {started2}");
            let _ = progress_matching(
                client,
                "reprobe-continue-run",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            {
                let conn = rusqlite::Connection::open(&continue_db).unwrap();
                conn.execute_batch(
                    "DROP TABLE _goodfetch_deliveries; CREATE TABLE _goodfetch_deliveries (broken INTEGER);",
                )
                .unwrap();
            }

            // Advance past the 60s reprobe interval and wait for the Sink failure to be recorded.
            advance(Duration::from_secs(65)).await;
            let mut continue_report_so_far = Value::Null;
            for _ in 0..20 {
                tokio::task::yield_now().await;
                let so_far = client
                    .call(
                        "run.report_so_far",
                        json!({ "run_id": "reprobe-continue-run" }),
                        &mut handler,
                    )
                    .await;
                let failed = so_far["result"]["sinks"]
                    .as_array()
                    .is_some_and(|sinks| {
                        sinks
                            .iter()
                            .any(|s| s["name"] == "warehouse" && s["status"] == "failed")
                    });
                continue_report_so_far = so_far;
                if failed {
                    break;
                }
                advance(Duration::from_millis(50)).await;
            }

            let continue_final = client
                .call(
                    "run.finish",
                    json!({ "run_id": "reprobe-continue-run" }),
                    &mut handler,
                )
                .await;
            (
                explained_batch,
                stop_report,
                continue_report_so_far,
                continue_final,
            )
        },
    )
    .0;

    for setting in explained_batch["result"]["settings"].as_array().unwrap() {
        assert_eq!(
            setting["yields_to"]["key"], "crawl.continuous.enabled",
            "expected batch yielding for {setting}"
        );
    }
    assert_eq!(
        stop_report["result"]["lifecycle"], "failed",
        "failing reprobe under on_sink_failure=stop must stop the Run: {stop_report}"
    );
    assert!(
        stop_report["result"]["sinks"]
            .as_array()
            .is_some_and(|sinks| sinks
                .iter()
                .any(|s| s["name"] == "warehouse" && s["status"] == "failed")),
        "failed Sink must be recorded in stop_report: {stop_report}"
    );
    assert_eq!(
        continue_report_so_far["result"]["lifecycle"], "running",
        "failing reprobe under on_sink_failure=continue must keep the Run running: {continue_report_so_far}"
    );
    assert!(
        continue_report_so_far["result"]["sinks"]
            .as_array()
            .is_some_and(|sinks| sinks
                .iter()
                .any(|s| s["name"] == "warehouse" && s["status"] == "failed")),
        "failed Sink must be recorded in run.report_so_far: {continue_report_so_far}"
    );
    assert_eq!(
        continue_final["result"]["lifecycle"], "finished",
        "continue run finishes cleanly when asked: {continue_final}"
    );
}

/// Regression for #5153: when a higher run epoch takes over a Continuous
/// crawl's fenced destination while the crawl is idle, the next periodic
/// `sink.reprobe_interval` tick detects supersession, stops the Sink silently
/// without marking it `failed` or triggering `crawl.on_sink_failure: stop`,
/// and never fires further reprobes against the destination (ADRs 0026 & 0139).
#[test]
fn continuous_crawl_reprobe_stops_superseded_sink_silently() {
    let env = TestEnv::new();
    let sink_db = env.folder().join("reprobe-superseded.sqlite");
    let sink_db_str = sink_db.to_string_lossy().into_owned();

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(|hop| {
            let path = hop.url.path();
            if path == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            (
                200,
                vec![("content-type".to_owned(), "text/html".to_owned())],
                "<html><body>ok</body></html>".to_owned(),
            )
        }),
    });
    let engine = engine_with_site(std::sync::Arc::clone(&site));

    let (after_first_reprobe, after_corrupt_window, final_report) = super::crawl_on(
        &engine,
        || super::Dependencies {
            environment: [(
                std::ffi::OsString::from("SINK_SUPERSEDED_DB"),
                std::ffi::OsString::from(&sink_db_str),
            )]
            .into(),
            ..dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |_: &Value| Reply::Records(vec![json!({ "sku": "A1" })]);
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "reprobe-superseded-run",
                        "seeds": [{ "url": "https://reprobe.test/item", "label": "page" }],
                        "datasets": [{ "name": "pages" }],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": { "policy": { "kind": "every", "interval": 172_800_000 } }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "min_sink_guarantee": "fenced",
                                "on_sink_failure": "stop",
                            },
                            "sink": { "reprobe_interval": 60_000 },
                            "sinks": {
                                "warehouse": {
                                    "type": "sqlite",
                                    "datasets": ["pages"],
                                    "destination": "env:SINK_SUPERSEDED_DB",
                                }
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ = progress_matching(
                client,
                "reprobe-superseded-run",
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;

            // A newer copy (epoch 2) takes over via a 0-Record probe while this
            // Continuous crawl sits idle.
            {
                let conn = rusqlite::Connection::open(&sink_db).unwrap();
                let sink = goodfetch_sink::SqliteSink::new(conn, "records");
                let mut newer = goodfetch_sink::Driver::new(
                    "warehouse",
                    sink,
                    goodfetch_sink::RunCopy {
                        run_id: "reprobe-superseded-run".to_owned(),
                        run_epoch: 2,
                    },
                    vec!["pages".to_owned()],
                );
                assert_eq!(
                    newer.probe().unwrap(),
                    goodfetch_sink::ProbeOutcome::Ready(goodfetch_sink::GuaranteeClass::Fenced)
                );
            }

            // Advance past the 60s reprobe interval: Sink::reprobe must detect
            // supersession and stop the Sink silently without failing the Run.
            advance(Duration::from_secs(65)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let after_first_reprobe = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "reprobe-superseded-run" }),
                    &mut handler,
                )
                .await;

            // Corrupt `_goodfetch_deliveries` and advance another reprobe window:
            // if the first reprobe stopped the superseded Sink, no second reprobe
            // fires and `on_sink_failure: stop` never triggers.
            {
                let conn = rusqlite::Connection::open(&sink_db).unwrap();
                conn.execute_batch(
                    "DROP TABLE _goodfetch_deliveries; CREATE TABLE _goodfetch_deliveries (broken INTEGER);",
                )
                .unwrap();
            }
            advance(Duration::from_secs(65)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let after_corrupt_window = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "reprobe-superseded-run" }),
                    &mut handler,
                )
                .await;

            let final_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "reprobe-superseded-run" }),
                    &mut handler,
                )
                .await;
            (after_first_reprobe, after_corrupt_window, final_report)
        },
    )
    .0;

    assert_eq!(
        after_first_reprobe["result"]["lifecycle"], "running",
        "superseded reprobe must not fail the Run under on_sink_failure=stop: {after_first_reprobe}"
    );
    assert!(
        !after_first_reprobe["result"]["sinks"]
            .as_array()
            .is_some_and(|sinks| sinks
                .iter()
                .any(|s| s["name"] == "warehouse" && s["status"] == "failed")),
        "superseded reprobe must not mark the Sink failed: {after_first_reprobe}"
    );
    assert_eq!(
        after_corrupt_window["result"]["lifecycle"], "running",
        "Sink must have stopped on the superseded reprobe rather than running another reprobe: {after_corrupt_window}"
    );
    assert!(
        !after_corrupt_window["result"]["sinks"]
            .as_array()
            .is_some_and(|sinks| sinks
                .iter()
                .any(|s| s["name"] == "warehouse" && s["status"] == "failed")),
        "stopped superseded Sink must never be marked failed on a later tick: {after_corrupt_window}"
    );
    assert_eq!(
        final_report["result"]["lifecycle"], "finished",
        "superseded continuous crawl must still finish cleanly when asked: {final_report}"
    );
}

/// Regression for D1: `goodfetch-sink` registers each Sink on `sink_acknowledgements`
/// and advances its watermark in `persist_state`, so `crawl.continuous.retention`
/// prunes Records acknowledged by every Sink while never pruning Records behind an
/// unacknowledged/failed Sink.
#[test]
fn continuous_retention_prunes_only_sink_acknowledged_records() {
    let env = TestEnv::new();
    let fast_db = env.folder().join("retention-fast.sqlite");
    let slow_db = env.folder().join("retention-slow.sqlite");
    let fast_db_str = fast_db.to_string_lossy().into_owned();
    let slow_db_str = slow_db.to_string_lossy().into_owned();

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(|hop| {
            if hop.url.path() == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            (
                200,
                vec![("content-type".to_owned(), "text/html".to_owned())],
                format!("<html><body>{}</body></html>", hop.url.path()),
            )
        }),
    });
    let engine = engine_with_site(site);
    let run_id = "retention-live-sinks";

    super::crawl_on(
        &engine,
        || super::Dependencies {
            environment: [
                (
                    std::ffi::OsString::from("RET_FAST_DB"),
                    std::ffi::OsString::from(&fast_db_str),
                ),
                (
                    std::ffi::OsString::from("RET_SLOW_DB"),
                    std::ffi::OsString::from(&slow_db_str),
                ),
            ]
            .into(),
            ..dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                let url = params["crawl_request"]["url"].as_str().unwrap_or("");
                Reply::Records(vec![json!({ "url": url })])
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [{ "url": "https://ret.test/p1", "label": "page" }],
                        "datasets": [{ "name": "pages" }],
                        "labels": {
                            "page": { "settings": { "revisit": { "policy": { "kind": "never" } } } }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true, "retention": 10_000 },
                                "on_sink_failure": "continue"
                            },
                            "sinks": {
                                "fast": {
                                    "type": "sqlite",
                                    "datasets": ["pages"],
                                    "destination": "env:RET_FAST_DB"
                                },
                                "slow": {
                                    "type": "sqlite",
                                    "datasets": ["pages"],
                                    "destination": "env:RET_SLOW_DB"
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ =
                progress_matching(client, run_id, |p| p["idle"] == json!(true), &mut handler).await;

            // Give both Sinks a brief tick to acknowledge record #1.
            for _ in 0..40 {
                tokio::task::yield_now().await;
                advance(Duration::from_millis(25)).await;
                let conn = super::run_file(&env, run_id);
                let min_ack: Option<i64> = conn
                    .query_row(
                        "SELECT min(acknowledged_number) FROM sink_acknowledgements WHERE dataset = 'pages'",
                        [],
                        |row| row.get(0),
                    )
                    .ok()
                    .flatten();
                let count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM sink_acknowledgements WHERE dataset = 'pages'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap_or(0);
                if count == 2 && min_ack == Some(1) {
                    break;
                }
            }

            // Break `slow` Sink so it fails before acknowledging record #2.
            {
                let conn = rusqlite::Connection::open(&slow_db).unwrap();
                conn.execute_batch(
                    "DROP TABLE records; CREATE TABLE records (broken INTEGER NOT NULL);",
                )
                .unwrap();
            }

            // Add seed #2 -> record #2 committed; `fast` acknowledges #2, `slow` stays at #1.
            let added = client
                .call(
                    "run.add_seed",
                    json!({ "run_id": run_id, "seed": { "url": "https://ret.test/p2", "label": "page" } }),
                    &mut handler,
                )
                .await;
            assert!(added["result"].is_object(), "add_seed failed: {added}");
            let _ = progress_matching(
                client,
                run_id,
                |p| p["idle"] == json!(true) && p["requests"]["succeeded"] == json!(2),
                &mut handler,
            )
            .await;

            // Advance past 10s retention so periodic maintenance prunes acknowledged records.
            advance(Duration::from_secs(12)).await;
            for _ in 0..20 {
                tokio::task::yield_now().await;
                advance(Duration::from_millis(50)).await;
                let conn = super::run_file(&env, run_id);
                let remaining: Vec<i64> = conn
                    .prepare("SELECT number FROM records WHERE dataset = 'pages' ORDER BY number")
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                if remaining == vec![2] {
                    break;
                }
            }

            let conn = super::run_file(&env, run_id);
            let remaining: Vec<i64> = conn
                .prepare("SELECT number FROM records WHERE dataset = 'pages' ORDER BY number")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(
                remaining,
                vec![2],
                "record #1 (acknowledged by both Sinks) must be pruned, record #2 (unacknowledged by slow) must remain"
            );

            let _ = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            let _ = client
                .call("run.report", json!({ "run_id": run_id }), &mut handler)
                .await;
        },
    );
}

/// Regression for D3: a standing syndication source failing a re-read backs off
/// by `revisit.on_error` instead of tight-looping, and page revisits ending
/// `skipped` or `blocked` clear their schedule instead of re-enqueueing forever.
#[test]
fn continuous_revisit_skipped_blocked_and_failing_source_do_not_tight_loop() {
    let env = TestEnv::new();
    let feed_fetches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let feed_fetches_http = std::sync::Arc::clone(&feed_fetches);
    let page_fetches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let page_fetches_http = std::sync::Arc::clone(&page_fetches);
    let block_fetches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let block_fetches_http = std::sync::Arc::clone(&block_fetches);

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let path = hop.url.path();
            if path == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            if path == "/feed.xml" {
                let n = feed_fetches_http.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return (
                        200,
                        vec![("content-type".to_owned(), "application/rss+xml".to_owned())],
                        r#"<?xml version="1.0"?><rss version="2.0"><channel><item><link>https://d3.test/p-skip</link></item><item><link>https://d3.test/p-block</link></item></channel></rss>"#.to_owned(),
                    );
                }
                return (
                    500,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    "upstream error".to_owned(),
                );
            }
            if path == "/p-skip" {
                let n = page_fetches_http.fetch_add(1, Ordering::SeqCst) + 1;
                return (
                    200,
                    vec![("content-type".to_owned(), "text/html".to_owned())],
                    format!("<html><body>skip-v{n}</body></html>"),
                );
            }
            let n = block_fetches_http.fetch_add(1, Ordering::SeqCst) + 1;
            (
                200,
                vec![("content-type".to_owned(), "text/html".to_owned())],
                format!("<html><body>block-v{n}</body></html>"),
            )
        }),
    });
    let engine = engine_with_site(site);
    let run_id = "d3-no-tight-loop";

    super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let skip_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let block_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut handler = |params: &Value| {
                let url = params["crawl_request"]["url"].as_str().unwrap_or("");
                if url.ends_with("/p-skip") {
                    if skip_seen.fetch_add(1, Ordering::SeqCst) >= 1 {
                        return Reply::Skips("skip on revisit");
                    }
                } else if url.ends_with("/p-block")
                    && block_seen.fetch_add(1, Ordering::SeqCst) >= 1
                {
                    return Reply::Blocked("captcha");
                }
                Reply::Records(vec![json!({ "url": url })])
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [
                            { "syndication": "https://d3.test/feed.xml", "rules": [{ "pattern": "**", "label": "page" }] }
                        ],
                        "datasets": [{ "name": "pages" }],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 60_000 },
                                        "change_check": "none"
                                    }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "retry": { "max": 0 },
                                "syndication": { "revisit": { "kind": "every", "interval": 60_000 } }
                            },
                            "revisit": { "on_error": 120_000 }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "start failed: {started}");
            let _ = progress_matching(
                client,
                run_id,
                |p| p["idle"] == json!(true) && p["requests"]["succeeded"] == json!(2),
                &mut handler,
            )
            .await;

            // Advance 61s so feed re-reads (500) and both pages revisit (skip & block).
            advance(Duration::from_secs(61)).await;
            let _ = progress_matching(
                client,
                run_id,
                |p| p["idle"] == json!(true) && feed_fetches.load(Ordering::SeqCst) >= 2,
                &mut handler,
            )
            .await;

            // Advance 10s (well under 120s revisit.on_error): nothing may tight-loop.
            advance(Duration::from_secs(10)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let _ = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            let _ = client
                .call("run.report", json!({ "run_id": run_id }), &mut handler)
                .await;
        },
    );

    assert_eq!(
        feed_fetches.load(Ordering::SeqCst),
        2,
        "failing standing source must back off by revisit.on_error instead of tight-looping"
    );
    assert_eq!(
        page_fetches.load(Ordering::SeqCst),
        2,
        "skipped revisit must clear next_visit_at instead of tight-looping"
    );
    assert_eq!(
        block_fetches.load(Ordering::SeqCst),
        2,
        "blocked revisit must clear next_visit_at instead of tight-looping"
    );
}

/// Regression for D5, D9.2, and D15: under `run_state.memory.budget: 0` (spilled),
/// a verified `WebSub` push still brings a source forward from SQLite, a verified
/// subscription multiplies the source's poll interval by `poll_factor` (12x),
/// the idle crawl wakes before expiry to send a renewal POST, and an unrenewed
/// lapsed lease emits `websub_lease_lapsed` and restores normal polling.
#[test]
fn websub_poll_factor_renewal_lapsed_lease_and_spilled_push() {
    let env = TestEnv::new();
    let feed_fetches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let feed_fetches_http = std::sync::Arc::clone(&feed_fetches);
    let (site, mut subscriptions) = site_with_hub(move |hop| {
        let url = hop.url.as_str();
        if url == "https://ws-spilled.test/feed.xml" {
            let n = feed_fetches_http.fetch_add(1, Ordering::SeqCst) + 1;
            return (
                200,
                vec![
                    ("content-type".to_owned(), "application/rss+xml".to_owned()),
                    (
                        "link".to_owned(),
                        r#"<https://hub.example/push>; rel="hub""#.to_owned(),
                    ),
                ],
                format!(
                    r#"<?xml version="1.0"?><rss version="2.0"><channel><item><link>https://ws-spilled.test/a{n}</link></item></channel></rss>"#
                ),
            );
        }
        (
            200,
            vec![("content-type".to_owned(), "text/html".to_owned())],
            format!("<html><body>{url}</body></html>"),
        )
    });
    let engine = engine_with_site(site);
    let run_id = "websub-spilled-lifecycle";
    let interval_ms = || {
        super::run_file(&env, run_id).query_row(
            "SELECT interval_ms FROM revisits WHERE identity = 'https://ws-spilled.test/feed.xml'",
            [],
            |row| row.get::<_, i64>(0),
        ).unwrap()
    };
    let (report, renewal, interval_verified, interval_after_lapse) = super::crawl_on(
        &engine,
        || listener_dependencies(&env),
        async |client| {
            let mut handler = |_: &Value| Reply::Records(vec![]);
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [
                            { "syndication": "https://ws-spilled.test/feed.xml", "rules": [{ "pattern": "**", "label": "page" }] }
                        ],
                        "labels": {
                            "page": { "settings": { "revisit": { "policy": { "kind": "never" } } } }
                        },
                        "settings": {
                            "run_state": { "memory": { "budget": 0 } },
                            "crawl": {
                                "continuous": { "enabled": true },
                                "syndication": {
                                    "revisit": { "kind": "every", "interval": 60_000 },
                                    "websub": { "mode": "on", "poll_factor": 12 }
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            let _ = progress_matching(
                client,
                run_id,
                |p| p["idle"] == json!(true),
                &mut handler,
            )
            .await;
            let form = subscription(&mut subscriptions, HUB).await;
            let sub_id = form
                .get("hub.callback")
                .unwrap()
                .strip_prefix("https://crawler.example/v1/websub/")
                .unwrap();
            let secret = form.get("hub.secret").unwrap();

            let registry = engine.websub();
            let verify_q = format!(
                "hub.mode=subscribe&hub.topic={}&hub.challenge=tok-spilled&hub.lease_seconds=300",
                goodfetch_engine::websub::encode_query_value("https://ws-spilled.test/feed.xml")
            );
            let (status, body) =
                goodfetch_engine::websub::handle_get_challenge(registry, sub_id, &verify_q);
            assert_eq!((status, body.as_str()), (200, "tok-spilled"));

            let payload = b"<feed>push</feed>";
            let sig = goodfetch_engine::websub::sign_sha256(secret, payload);
            let before_push = tokio::time::Instant::now();
            assert!((200..300).contains(&goodfetch_engine::websub::handle_post_delivery(
                registry,
                sub_id,
                Some(&sig),
                payload,
            )));
            let _ = progress_matching(
                client,
                run_id,
                |p| p["idle"] == json!(true) && feed_fetches.load(Ordering::SeqCst) >= 2,
                &mut handler,
            )
            .await;
            assert!(
                before_push.elapsed() < Duration::from_secs(30),
                "spilled-mode push must wake immediately: {:?}",
                before_push.elapsed()
            );

            let interval_verified = interval_ms();

            // The hub does not verify the renewal. The lease expires after 300 s,
            // before the next poll at 720 s.
            advance(Duration::from_secs(250)).await;
            let renewal = subscription(&mut subscriptions, HUB).await;
            assert_eq!(renewal["hub.callback"], form["hub.callback"]);
            advance(Duration::from_secs(480)).await;
            let _ = progress_matching(
                client,
                run_id,
                |p| p["idle"] == json!(true) && feed_fetches.load(Ordering::SeqCst) >= 3,
                &mut handler,
            )
            .await;
            let interval_after_lapse = interval_ms();

            let _ = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            let report = client
                .call("run.report", json!({ "run_id": run_id }), &mut handler)
                .await;
            (report, renewal, interval_verified, interval_after_lapse)
        },
    )
    .0;

    assert_eq!(renewal["hub.mode"], "subscribe");
    assert_eq!(renewal["hub.topic"], "https://ws-spilled.test/feed.xml");
    assert_eq!(
        interval_verified, 720_000,
        "verified WebSub subscription must slow poll interval by 12x (60s -> 720s)"
    );
    assert_eq!(
        interval_after_lapse, 60_000,
        "lapsed WebSub lease must restore normal 60s polling interval"
    );
    let warnings = report["result"]["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().any(|w| w["code"] == "websub_lease_lapsed"),
        "expected websub_lease_lapsed warning after lease expiry: {warnings:?}"
    );
}

/// Regression for D8 & D10:
/// - Under `run_state.memory.budget: 0`, revisiting `unchanged` and `failed` URLs
///   keeps in-memory `Tally` (`run.report_so_far`) identical to SQLite `run.report`.
/// - When `write_source` forgets a stale identity under `crawl.continuous.forget_after`,
///   its old `work_item` is evicted from `RevisitTracker` and never revisited alongside
///   the newly admitted `work_item`.
#[test]
fn spilled_revisit_tally_and_source_forget_evict_revisits() {
    let env = TestEnv::new();
    let unchanged_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unchanged_http = std::sync::Arc::clone(&unchanged_hits);
    let fail_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fail_http = std::sync::Arc::clone(&fail_hits);
    let d10_page_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let d10_page_http = std::sync::Arc::clone(&d10_page_hits);

    let site = std::sync::Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |hop| {
            let path = hop.url.path();
            if path == "/robots.txt" {
                return (
                    200,
                    vec![("content-type".to_owned(), "text/plain".to_owned())],
                    String::new(),
                );
            }
            match path {
                "/unchanged" => {
                    let n = unchanged_http.fetch_add(1, Ordering::SeqCst) + 1;
                    if n >= 2 {
                        return (304, vec![], String::new());
                    }
                    (
                        200,
                        vec![
                            ("content-type".to_owned(), "text/html".to_owned()),
                            ("etag".to_owned(), "\"v1\"".to_owned()),
                        ],
                        "<html><body>same</body></html>".to_owned(),
                    )
                }
                "/flaky" => {
                    let n = fail_http.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 2 {
                        return (500, vec![], "boom".to_owned());
                    }
                    (
                        200,
                        vec![("content-type".to_owned(), "text/html".to_owned())],
                        format!("<html><body>ok-v{n}</body></html>"),
                    )
                }
                "/d10-feed.xml" => (
                    200,
                    vec![("content-type".to_owned(), "application/rss+xml".to_owned())],
                    r#"<?xml version="1.0"?><rss version="2.0"><channel><item><link>https://d8d10.test/story</link></item></channel></rss>"#.to_owned(),
                ),
                "/story" => {
                    let n = d10_page_http.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        200,
                        vec![("content-type".to_owned(), "text/html".to_owned())],
                        format!("<html><body>story-{n}</body></html>"),
                    )
                }
                _ => (404, vec![], String::new()),
            }
        }),
    });
    let engine = engine_with_site(site);

    let (so_far, final_report, d10_revisit_rows) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut handler = |_: &Value| Reply::Records(vec![]);

            // Part 1 (D8): spilled revisits of `unchanged` and `failed` URLs.
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "d8-spilled-tally",
                        "seeds": [
                            { "url": "https://d8d10.test/unchanged", "label": "page" },
                            { "url": "https://d8d10.test/flaky", "label": "page" }
                        ],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 30_000 },
                                        "on_error": 30_000
                                    }
                                }
                            }
                        },
                        "settings": {
                            "run_state": { "memory": { "budget": 0 } },
                            "crawl": { "continuous": { "enabled": true }, "retry": { "max": 0 } }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            let _ = progress_matching(
                client,
                "d8-spilled-tally",
                |p| p["idle"] == json!(true) && p["requests"]["succeeded"] == json!(2),
                &mut handler,
            )
            .await;

            // Round 2 (30s): /unchanged -> 304 (unchanged), /flaky -> 500 (failed).
            advance(Duration::from_secs(31)).await;
            let _ = progress_matching(
                client,
                "d8-spilled-tally",
                |p| p["idle"] == json!(true) && unchanged_hits.load(Ordering::SeqCst) >= 2 && fail_hits.load(Ordering::SeqCst) >= 2,
                &mut handler,
            )
            .await;

            // Round 3 (60s): /unchanged -> 304 (reopens Unchanged!), /flaky -> 200 (reopens Failed!).
            advance(Duration::from_secs(31)).await;
            let _ = progress_matching(
                client,
                "d8-spilled-tally",
                |p| p["idle"] == json!(true) && unchanged_hits.load(Ordering::SeqCst) >= 3 && fail_hits.load(Ordering::SeqCst) >= 3,
                &mut handler,
            )
            .await;

            let so_far = client
                .call(
                    "run.report_so_far",
                    json!({ "run_id": "d8-spilled-tally" }),
                    &mut handler,
                )
                .await;
            let _ = client
                .call(
                    "run.finish",
                    json!({ "run_id": "d8-spilled-tally" }),
                    &mut handler,
                )
                .await;
            let final_report = client
                .call(
                    "run.report",
                    json!({ "run_id": "d8-spilled-tally" }),
                    &mut handler,
                )
                .await;

            // Part 2 (D10): standing feed triggers `forget_stale` in `write_source`.
            let started2 = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "d10-source-forget",
                        "seeds": [
                            { "syndication": "https://d8d10.test/d10-feed.xml", "rules": [{ "pattern": "**", "label": "page" }] }
                        ],
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 30_000 },
                                        "change_check": "none"
                                    }
                                }
                            }
                        },
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true, "forget_after": 15_000 },
                                "syndication": { "revisit": { "kind": "every", "interval": 20_000 } }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started2["result"].is_object(), "{started2}");
            let _ = progress_matching(
                client,
                "d10-source-forget",
                |p| p["idle"] == json!(true) && d10_page_hits.load(Ordering::SeqCst) >= 1,
                &mut handler,
            )
            .await;

            // Advance 21s (past forget_after=15s and feed revisit=20s, before page revisit=30s):
            // feed re-reads, `write_source` forgets stale /story (old work_item) and admits a new one.
            advance(Duration::from_secs(21)).await;
            let _ = progress_matching(
                client,
                "d10-source-forget",
                |p| p["idle"] == json!(true) && d10_page_hits.load(Ordering::SeqCst) >= 2,
                &mut handler,
            )
            .await;

            // Advance 12s past old work_item's 30s revisit time (33s total, before new work_item's 51s):
            // old forgotten work_item must NOT be revisited!
            advance(Duration::from_secs(12)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let hits_after_old_due = d10_page_hits.load(Ordering::SeqCst);
            assert_eq!(
                hits_after_old_due, 2,
                "forgotten old work_item must be evicted from RevisitTracker and not revisited at t=30s"
            );

            let _ = client
                .call(
                    "run.finish",
                    json!({ "run_id": "d10-source-forget" }),
                    &mut handler,
                )
                .await;
            let _ = client
                .call(
                    "run.report",
                    json!({ "run_id": "d10-source-forget" }),
                    &mut handler,
                )
                .await;

            let conn = super::run_file(&env, "d10-source-forget");
            let rows: i64 = conn
                .query_row(
                    "SELECT count(*) FROM revisits WHERE identity = 'https://d8d10.test/story'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            (so_far, final_report, rows)
        },
    )
    .0;

    assert_eq!(
        so_far["result"]["requests"]["succeeded"],
        json!(1),
        "spilled Tally succeeded count must match SQLite: {so_far}"
    );
    assert_eq!(
        so_far["result"]["requests"]["unchanged"],
        json!(1),
        "spilled Tally unchanged count must match SQLite: {so_far}"
    );
    assert_eq!(
        so_far["result"]["requests"]["failed"],
        json!(0),
        "spilled Tally failed count must match SQLite after recovery: {so_far}"
    );
    assert_eq!(
        so_far["result"]["requests"], final_report["result"]["requests"],
        "in-memory Tally and SQLite final report must agree with zero drift"
    );
    assert_eq!(
        d10_revisit_rows, 1,
        "only the newly admitted work_item should remain in revisits"
    );
}
