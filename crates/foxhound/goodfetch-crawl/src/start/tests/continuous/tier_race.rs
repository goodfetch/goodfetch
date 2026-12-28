//! Continuous crawl Revisit, response-settlement, and redirect-duplicate parity
//! for `fetch.tier_race` winners (`Won::First` and `Won::Navigation`) on the
//! paused clock (Spec #5154, ticket #5170; ADRs 0040, 0118, 0120, 0129, 0139).

#![expect(
    clippy::disallowed_methods,
    reason = "tests read trace files after the engine stops and use paused-clock sleep"
)]
#![expect(
    clippy::disallowed_types,
    reason = "in-memory scripted browser records calls under plain locks, on no loom path"
)]

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{FetchTiers, Hop, Reuse, Sending, Sent, Transport};
use goodfetch_memory_site::Whole;
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{
    BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, FetchObservation, FetchedBody,
    HandlerPages as _, Opening, OwnFetch, PageValue, PooledSession, ServedFormatsAhead,
};
use goodfetch_protocol::home::{RUN_TRACE_PROVENANCE, RUN_TRACE_REQUESTS};
use goodfetch_protocol::page::{
    FormatsRequest, Navigated, PageFormats, PageId, PageResponse, ResponseRedirect, SessionId,
};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::super::{Reply, crawl_on, dependencies, engine_with, run_file, run_folder};
use super::{advance, progress_matching};

#[derive(Clone, Debug)]
struct ScriptedFetch {
    delay: Duration,
    url: String,
    status: u16,
    headers: Vec<(String, String)>,
    html: String,
}

impl ScriptedFetch {
    fn html(url: impl Into<String>, delay: Duration, status: u16, html: impl Into<String>) -> Self {
        Self {
            delay,
            url: url.into(),
            status,
            headers: vec![(
                "content-type".to_owned(),
                "text/html; charset=utf-8".to_owned(),
            )],
            html: html.into(),
        }
    }
}

#[derive(Clone, Debug)]
struct ScriptedNav {
    delay: Duration,
    url: String,
    status: u16,
    headers: BTreeMap<String, String>,
    html: String,
    redirect_chain: Vec<ResponseRedirect>,
}

impl ScriptedNav {
    fn html(url: impl Into<String>, delay: Duration, status: u16, html: impl Into<String>) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        );
        Self {
            delay,
            url: url.into(),
            status,
            headers,
            html: html.into(),
            redirect_chain: Vec::new(),
        }
    }
}

type FetchFn = Box<dyn Fn(&str) -> ScriptedFetch + Send + Sync>;
type NavFn = Box<dyn Fn(&str) -> ScriptedNav + Send + Sync>;

struct RacingBrowserPages {
    on_fetch: FetchFn,
    on_nav: NavFn,
    next_id: AtomicU64,
    pages: Mutex<HashMap<PageId, ScriptedNav>>,
    fetched_urls: Mutex<Vec<String>>,
    opened_urls: Mutex<Vec<String>>,
}

impl RacingBrowserPages {
    fn new(
        on_fetch: impl Fn(&str) -> ScriptedFetch + Send + Sync + 'static,
        on_nav: impl Fn(&str) -> ScriptedNav + Send + Sync + 'static,
    ) -> Self {
        Self {
            on_fetch: Box::new(on_fetch),
            on_nav: Box::new(on_nav),
            next_id: AtomicU64::new(1),
            pages: Mutex::new(HashMap::new()),
            fetched_urls: Mutex::new(Vec::new()),
            opened_urls: Mutex::new(Vec::new()),
        }
    }

    fn fetch_count(&self, url: &str) -> usize {
        self.fetched_urls
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.as_str() == url)
            .count()
    }

    fn open_count(&self, url: &str) -> usize {
        self.opened_urls
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.as_str() == url)
            .count()
    }
}

impl BrowserPages for RacingBrowserPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        let url = own.url.to_owned();
        Box::pin(async move {
            self.opened_urls.lock().unwrap().push(url.clone());
            let spec = (self.on_nav)(&url);
            if !spec.delay.is_zero() {
                tokio::time::sleep(spec.delay).await;
            }
            let id = PageId(format!(
                "race-nav-{}",
                self.next_id.fetch_add(1, Ordering::SeqCst)
            ));
            let response = PageResponse {
                url: spec.url.clone(),
                status: spec.status,
                status_text: if spec.status == 200 {
                    "OK".to_owned()
                } else {
                    spec.status.to_string()
                },
                headers: spec.headers.clone(),
                encoding: Some("UTF-8".to_owned()),
                request_id: format!("nav-req-{}", id.0),
                from_service_worker: false,
                redirect_chain: spec.redirect_chain.clone(),
            };
            self.pages.lock().unwrap().insert(id.clone(), spec);
            Ok((
                id,
                Navigated {
                    response: Some(response),
                },
            ))
        })
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        self.pages.lock().unwrap().remove(page_id);
        Box::pin(std::future::ready(()))
    }

    fn retire<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a SessionId,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn fetch<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        _value: PageValue,
        request: &'a EngineFetch,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>> {
        let url = request.url.clone();
        Box::pin(async move {
            self.fetched_urls.lock().unwrap().push(url.clone());
            let spec = (self.on_fetch)(&url);
            if !spec.delay.is_zero() {
                tokio::time::sleep(spec.delay).await;
            }
            Ok(EngineFetched {
                url: spec.url,
                status: spec.status,
                headers: spec.headers,
                body: FetchedBody::Whole(spec.html.into_bytes()),
                forwarded: false,
                observation: FetchObservation::Live,
            })
        })
    }

    fn document_request<'a>(
        &'a self,
        _run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a PageId,
        _host: &'a str,
    ) -> Opening<'a, Option<ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        _function: &'static str,
        _argument: Value,
        _cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        let answer = if operation == "revisit.signature" {
            self.pages
                .lock()
                .unwrap()
                .get(page_id)
                .map(|page| json!({ "html": page.html, "base": page.url }))
        } else {
            None
        };
        Box::pin(std::future::ready(Ok(answer)))
    }

    fn formats<'a>(
        &'a self,
        _page_id: &'a PageId,
        _request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>> {
        unreachable!("formats not called in scripted tier-race test")
    }

    fn served_formats<'a>(
        &'a self,
        _run: &'a BrowserRun,
        _request: FormatsRequest,
        _label: Option<goodfetch_fetch_tier::BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
        Box::pin(std::future::ready(None))
    }

    fn prepare_served_formats(&self, _run: &BrowserRun) {}

    fn classify(&self, _response: &PageResponse, _markup: &str) -> Option<Block> {
        None
    }
}

struct StubTransport;

impl Transport for StubTransport {
    fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(std::future::ready(Ok(Sent {
            status: 404,
            headers: [("content-type", "text/plain")].into_iter().collect(),
            body: Box::new(Whole::new("not found")),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            forwarded: false,
            origin: None,
        })))
    }
}

fn racing_tiers(pages: Arc<RacingBrowserPages>) -> FetchTiers {
    let fetch_tiers = FetchTiers::serving(Arc::new(StubTransport));
    fetch_tiers.opened(pages as Arc<dyn BrowserPages>);
    fetch_tiers
}

fn read_jsonl(env: &TestEnv, run_id: &str, relative: &str) -> Vec<Value> {
    let path = run_folder(env, run_id).join(relative);
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn race_winners(env: &TestEnv, run_id: &str) -> Vec<(String, String)> {
    read_jsonl(env, run_id, RUN_TRACE_PROVENANCE)
        .into_iter()
        .filter(|entry| entry["action"] == "tier_race")
        .map(|entry| {
            (
                entry["label"].as_str().unwrap_or_default().to_owned(),
                entry["winner"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

async fn add_seed(
    client: &mut super::super::Client,
    run_id: &str,
    url: &str,
    label: &str,
    handler: &mut impl FnMut(&Value) -> Reply,
) {
    let added = client
        .call(
            "run.add_seed",
            json!({
                "run_id": run_id,
                "seed": { "url": url, "label": label },
            }),
            handler,
        )
        .await;
    assert!(added["result"].is_object(), "run.add_seed failed: {added}");
}

async fn wait_idle_after_work(
    client: &mut super::super::Client,
    run_id: &str,
    work_started: impl Fn() -> bool,
    handler: &mut impl FnMut(&Value) -> Reply,
) -> Value {
    let mut after: Option<Value> = None;
    for _ in 0..64 {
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
        if result["idle"] == true && work_started() {
            return result;
        }
        after = Some(result["position"].clone());
    }
    panic!("progress did not become idle with expected work within 64 snapshots");
}

fn unparsable_retry_afters(env: &TestEnv, run_id: &str) -> Vec<Value> {
    read_jsonl(env, run_id, RUN_TRACE_REQUESTS)
        .into_iter()
        .filter(|entry| entry["event"] == "crawl.retry_after_unparsable")
        .map(|entry| entry["data"].clone())
        .collect()
}

/// Under Continuous crawls with `fetch.tier_race`, `Won::First` (`browser_fetch`):
/// - persists `revisit_meta` with `last_tier = "browser_fetch"` and Page signature,
/// - skips unchanged Revisits under `revisit.on_unchanged: skip` without invoking the handler,
/// - invokes the handler under `revisit.on_unchanged: handler` while recording `SameSignature`,
/// - enforces `revisit_gone` before `status_rejected` on 404/410 Revisits (`consecutive_gone` -> `gone`).
#[test]
fn tier_race_won_first_continuous_revisit_skip_handler_and_gone() {
    let env = TestEnv::new();
    let skip_hits = Arc::new(AtomicUsize::new(0));
    let skip_hits_f = Arc::clone(&skip_hits);

    let pages = Arc::new(RacingBrowserPages::new(
        move |url| {
            if url.ends_with("/skip-item") {
                match skip_hits_f.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => ScriptedFetch::html(
                        url,
                        Duration::from_millis(10),
                        200,
                        "<html><body><h1>Item</h1><p>Stable copy</p></body></html>",
                    ),
                    2 => ScriptedFetch::html(
                        url,
                        Duration::from_millis(10),
                        404,
                        "<html><body>Missing</body></html>",
                    ),
                    _ => ScriptedFetch::html(
                        url,
                        Duration::from_millis(10),
                        410,
                        "<html><body>Gone</body></html>",
                    ),
                }
            } else {
                ScriptedFetch::html(
                    url,
                    Duration::from_millis(10),
                    200,
                    "<html><body><h1>Page</h1><p>Body</p></body></html>",
                )
            }
        },
        move |url| {
            // Slower than fetch so Won::First always wins once sampled.
            ScriptedNav::html(
                url,
                Duration::from_millis(600),
                200,
                "<html><body><h1>Page</h1><p>Body</p></body></html>",
            )
        },
    ));
    let fetch_tiers = racing_tiers(Arc::clone(&pages));
    let engine = engine_with(fetch_tiers.clone());

    let skip_handler_calls = Rc::new(Cell::new(0usize));
    let handler_mode_calls = Rc::new(Cell::new(0usize));
    let skip_c = Rc::clone(&skip_handler_calls);
    let handler_c = Rc::clone(&handler_mode_calls);
    let mut handler = move |params: &Value| {
        let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
        if url.ends_with("/skip-item") {
            skip_c.set(skip_c.get() + 1);
        } else if url.ends_with("/handler-item") {
            handler_c.set(handler_c.get() + 1);
        }
        Reply::Records(vec![json!({ "url": url })])
    };

    let (
        persisted_tier,
        persisted_sig,
        mid_gone,
        handler_first_iv,
        handler_second_iv,
        handler_visits,
        handler_changes,
        outcomes,
        report,
    ) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "race-first-revisit",
                        "seeds": [
                            { "url": "https://race.test/learn-skip", "label": "skip_label" },
                            { "url": "https://race.test/learn-handler", "label": "handler_label" },
                        ],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true }, "handler": { "concurrency": 1 } },
                            "fetch": { "tier": "auto", "tier_race": true, "http_from": "browser", "sample": { "count": 1 } },
                            "consent": { "handling": "off" },
                            "site_preferences": { "respect_robots_txt": false },
                            "politeness": { "domain": { "concurrency": 2, "delay": 0 } },
                        },
                        "labels": {
                            "skip_label": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "signature",
                                        "on_unchanged": "skip",
                                        "gone_after": 2,
                                        "on_error": 5_000,
                                    }
                                }
                            },
                            "handler_label": {
                                "settings": {
                                    "revisit": {
                                        "policy": {
                                            "kind": "adaptive",
                                            "initial": 5_000,
                                            "min": 5_000,
                                            "max": 60_000,
                                        },
                                        "change_check": "signature",
                                        "on_unchanged": "handler",
                                    }
                                }
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            // Wait for both learning samples to finish.
            let _ = wait_idle_after_work(
                client,
                "race-first-revisit",
                || {
                    pages.fetch_count("https://race.test/learn-skip") >= 1
                        && pages.fetch_count("https://race.test/learn-handler") >= 1
                },
                &mut handler,
            )
            .await;

            // Enqueue the two items that will race on learned labels.
            add_seed(
                client,
                "race-first-revisit",
                "https://race.test/skip-item",
                "skip_label",
                &mut handler,
            )
            .await;
            add_seed(
                client,
                "race-first-revisit",
                "https://race.test/handler-item",
                "handler_label",
                &mut handler,
            )
            .await;

            let _ = wait_idle_after_work(
                client,
                "race-first-revisit",
                || {
                    pages.fetch_count("https://race.test/skip-item") >= 1
                        && pages.fetch_count("https://race.test/handler-item") >= 1
                },
                &mut handler,
            )
            .await;
            assert_eq!(skip_handler_calls.get(), 1);
            assert_eq!(handler_mode_calls.get(), 1);

            let conn = run_file(&env, "race-first-revisit");
            let (persisted_tier, persisted_sig): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT last_tier, signature FROM revisits WHERE identity = 'https://race.test/skip-item'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let handler_first_iv: i64 = conn
                .query_row(
                    "SELECT interval_ms FROM revisits WHERE identity = 'https://race.test/handler-item'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);

            // Revisit 1: /skip-item unchanged (skips handler); /handler-item unchanged (calls handler + SameSignature).
            advance(Duration::from_millis(
                u64::try_from(handler_first_iv).unwrap().max(5_000) + 1_000,
            ))
            .await;
            let _ = progress_matching(
                client,
                "race-first-revisit",
                |p| {
                    p["idle"] == true
                        && pages.fetch_count("https://race.test/skip-item") >= 2
                        && handler_mode_calls.get() >= 2
                },
                &mut handler,
            )
            .await;
            assert_eq!(
                skip_handler_calls.get(),
                1,
                "unchanged Won::First revisit under on_unchanged: skip must not invoke handler"
            );

            // Revisit 2: /skip-item returns 404 -> consecutive_gone = 1.
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "race-first-revisit",
                |p| p["idle"] == true && pages.fetch_count("https://race.test/skip-item") >= 3,
                &mut handler,
            )
            .await;
            let conn = run_file(&env, "race-first-revisit");
            let mid_gone: i64 = conn
                .query_row(
                    "SELECT consecutive_gone FROM revisits WHERE identity = 'https://race.test/skip-item'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);

            // Revisit 3: /skip-item returns 410 -> consecutive_gone = 2 -> gone.
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "race-first-revisit",
                |p| p["idle"] == true && pages.fetch_count("https://race.test/skip-item") >= 4,
                &mut handler,
            )
            .await;

            let conn = run_file(&env, "race-first-revisit");
            let (handler_second_iv, handler_visits, handler_changes): (i64, i64, i64) = conn
                .query_row(
                    "SELECT interval_ms, visits, changes FROM revisits WHERE identity = 'https://race.test/handler-item'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            drop(conn);

            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "race-first-revisit" }),
                    &mut handler,
                )
                .await;
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "race-first-revisit" }),
                    &mut handler,
                )
                .await;
            (
                persisted_tier,
                persisted_sig,
                mid_gone,
                handler_first_iv,
                handler_second_iv,
                handler_visits,
                handler_changes,
                outcomes,
                report,
            )
        },
    )
    .0;

    assert_eq!(
        persisted_tier.as_deref(),
        Some("browser_fetch"),
        "Won::First must persist revisit_meta.tier = sent_on (browser_fetch)"
    );
    assert!(
        persisted_sig.as_deref().is_some_and(|s| !s.is_empty()),
        "Won::First must persist Page signature"
    );
    assert_eq!(
        mid_gone, 1,
        "404 revisit on Won::First must set consecutive_gone = 1"
    );
    assert_eq!(
        skip_handler_calls.get(),
        1,
        "unchanged and 404/410 revisits on Won::First must never invoke handler"
    );
    assert!(
        handler_visits >= 2 && handler_changes == 1,
        "on_unchanged: handler on Won::First must record SameSignature (visits={handler_visits}, changes={handler_changes})"
    );
    assert!(
        handler_second_iv > handler_first_iv,
        "adaptive interval must grow after SameSignature on Won::First: {handler_first_iv} -> {handler_second_iv}"
    );
    let skip_outcome = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["request"]["url"] == "https://race.test/skip-item")
        .expect("skip-item outcome");
    assert_eq!(skip_outcome["kind"], "gone", "{skip_outcome}");
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let winners = race_winners(&env, "race-first-revisit");
    assert!(
        winners
            .iter()
            .any(|(label, winner)| label == "skip_label" && winner == "browser_fetch"),
        "expected browser_fetch to win race for skip_label: {winners:?}"
    );
    assert!(fetch_tiers.table_counts().is_empty());
}

/// Under Continuous crawls with `fetch.tier_race`, `Won::Navigation` (`browser`):
/// - persists `revisit_meta` with `last_tier = "browser"` and Page signature via `browser_revisit_unchanged`,
/// - skips unchanged Revisits under `revisit.on_unchanged: skip` and invokes handler on change,
/// - invokes the handler under `revisit.on_unchanged: handler` while recording `SameSignature`,
/// - enforces `revisit_gone` before `status_rejected` on 404/410 Revisits.
#[test]
fn tier_race_won_navigation_continuous_revisit_signature_skip_handler_and_gone() {
    let env = TestEnv::new();
    let nav_skip_hits = Arc::new(AtomicUsize::new(0));
    let nav_skip_hits_n = Arc::clone(&nav_skip_hits);

    let pages = Arc::new(RacingBrowserPages::new(
        move |url| {
            if url.contains("/learn-") {
                ScriptedFetch::html(
                    url,
                    Duration::from_millis(10),
                    200,
                    "<html><body><h1>Learn</h1><p>Static</p></body></html>",
                )
            } else {
                // Slow fetch so Won::Navigation always wins the race.
                ScriptedFetch::html(
                    url,
                    Duration::from_secs(3),
                    200,
                    "<html><body><h1>Slow fetch</h1></body></html>",
                )
            }
        },
        move |url| {
            if url.ends_with("/nav-skip") {
                match nav_skip_hits_n.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => ScriptedNav::html(
                        url,
                        Duration::from_millis(50),
                        200,
                        "<html><body><h1>Nav</h1><p>Initial body</p></body></html>",
                    ),
                    2 => ScriptedNav::html(
                        url,
                        Duration::from_millis(50),
                        200,
                        "<html><body><h1>Nav</h1><p>Changed body</p></body></html>",
                    ),
                    3 => ScriptedNav::html(
                        url,
                        Duration::from_millis(50),
                        404,
                        "<html><body>Not found</body></html>",
                    ),
                    _ => ScriptedNav::html(
                        url,
                        Duration::from_millis(50),
                        410,
                        "<html><body>Gone</body></html>",
                    ),
                }
            } else if url.ends_with("/nav-handler") {
                ScriptedNav::html(
                    url,
                    Duration::from_millis(50),
                    200,
                    "<html><body><h1>Stable</h1><p>Same text</p></body></html>",
                )
            } else {
                ScriptedNav::html(
                    url,
                    Duration::from_millis(50),
                    200,
                    "<html><body><h1>Learn</h1><p>Static</p></body></html>",
                )
            }
        },
    ));
    let fetch_tiers = racing_tiers(Arc::clone(&pages));
    let engine = engine_with(fetch_tiers.clone());

    let skip_handler_calls = Rc::new(Cell::new(0usize));
    let handler_mode_calls = Rc::new(Cell::new(0usize));
    let skip_c = Rc::clone(&skip_handler_calls);
    let handler_c = Rc::clone(&handler_mode_calls);
    let mut handler = move |params: &Value| {
        let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
        if url.ends_with("/nav-skip") {
            skip_c.set(skip_c.get() + 1);
        } else if url.ends_with("/nav-handler") {
            handler_c.set(handler_c.get() + 1);
        }
        Reply::Records(vec![json!({ "url": url })])
    };

    let (
        persisted_tier,
        persisted_sig,
        mid_gone,
        handler_first_iv,
        handler_second_iv,
        handler_visits,
        handler_changes,
        outcomes,
        report,
    ) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "race-nav-revisit",
                        "seeds": [
                            { "url": "https://race.test/learn-nav-skip", "label": "nav_skip" },
                            { "url": "https://race.test/learn-nav-handler", "label": "nav_handler" },
                        ],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true }, "handler": { "concurrency": 1 } },
                            "fetch": { "tier": "auto", "tier_race": true, "http_from": "browser", "sample": { "count": 1 } },
                            "consent": { "handling": "off" },
                            "site_preferences": { "respect_robots_txt": false },
                            "politeness": { "domain": { "concurrency": 2, "delay": 0 } },
                        },
                        "labels": {
                            "nav_skip": {
                                "settings": {
                                    "revisit": {
                                        "policy": { "kind": "every", "interval": 5_000 },
                                        "change_check": "conditional+signature",
                                        "on_unchanged": "skip",
                                        "gone_after": 2,
                                        "on_error": 5_000,
                                    }
                                }
                            },
                            "nav_handler": {
                                "settings": {
                                    "revisit": {
                                        "policy": {
                                            "kind": "adaptive",
                                            "initial": 5_000,
                                            "min": 5_000,
                                            "max": 60_000,
                                        },
                                        "change_check": "signature",
                                        "on_unchanged": "handler",
                                    }
                                }
                            },
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            let _ = wait_idle_after_work(
                client,
                "race-nav-revisit",
                || {
                    pages.open_count("https://race.test/learn-nav-skip") >= 1
                        && pages.open_count("https://race.test/learn-nav-handler") >= 1
                },
                &mut handler,
            )
            .await;

            add_seed(
                client,
                "race-nav-revisit",
                "https://race.test/nav-skip",
                "nav_skip",
                &mut handler,
            )
            .await;
            add_seed(
                client,
                "race-nav-revisit",
                "https://race.test/nav-handler",
                "nav_handler",
                &mut handler,
            )
            .await;

            let _ = wait_idle_after_work(
                client,
                "race-nav-revisit",
                || {
                    pages.open_count("https://race.test/nav-skip") >= 1
                        && pages.open_count("https://race.test/nav-handler") >= 1
                },
                &mut handler,
            )
            .await;
            assert_eq!(skip_handler_calls.get(), 1);
            assert_eq!(handler_mode_calls.get(), 1);

            let conn = run_file(&env, "race-nav-revisit");
            let (persisted_tier, persisted_sig): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT last_tier, signature FROM revisits WHERE identity = 'https://race.test/nav-skip'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let handler_first_iv: i64 = conn
                .query_row(
                    "SELECT interval_ms FROM revisits WHERE identity = 'https://race.test/nav-handler'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);

            // Revisit 1: /nav-skip unchanged (skip handler); /nav-handler unchanged (calls handler + SameSignature).
            advance(Duration::from_millis(
                u64::try_from(handler_first_iv).unwrap().max(5_000) + 1_000,
            ))
            .await;
            let _ = progress_matching(
                client,
                "race-nav-revisit",
                |p| {
                    p["idle"] == true
                        && pages.open_count("https://race.test/nav-skip") >= 2
                        && handler_mode_calls.get() >= 2
                },
                &mut handler,
            )
            .await;
            assert_eq!(
                skip_handler_calls.get(),
                1,
                "unchanged Won::Navigation revisit under on_unchanged: skip must not invoke handler"
            );

            // Revisit 2: /nav-skip body changed -> invokes handler (call #2).
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "race-nav-revisit",
                |p| p["idle"] == true && pages.open_count("https://race.test/nav-skip") >= 3,
                &mut handler,
            )
            .await;
            assert_eq!(
                skip_handler_calls.get(),
                2,
                "changed Won::Navigation revisit must invoke handler"
            );

            // Revisit 3: /nav-skip returns 404 -> consecutive_gone = 1.
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "race-nav-revisit",
                |p| p["idle"] == true && pages.open_count("https://race.test/nav-skip") >= 4,
                &mut handler,
            )
            .await;
            let conn = run_file(&env, "race-nav-revisit");
            let mid_gone: i64 = conn
                .query_row(
                    "SELECT consecutive_gone FROM revisits WHERE identity = 'https://race.test/nav-skip'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);

            // Revisit 4: /nav-skip returns 410 -> gone.
            advance(Duration::from_secs(6)).await;
            let _ = progress_matching(
                client,
                "race-nav-revisit",
                |p| p["idle"] == true && pages.open_count("https://race.test/nav-skip") >= 5,
                &mut handler,
            )
            .await;

            let conn = run_file(&env, "race-nav-revisit");
            let (handler_second_iv, handler_visits, handler_changes): (i64, i64, i64) = conn
                .query_row(
                    "SELECT interval_ms, visits, changes FROM revisits WHERE identity = 'https://race.test/nav-handler'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            drop(conn);

            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "race-nav-revisit" }),
                    &mut handler,
                )
                .await;
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "race-nav-revisit" }),
                    &mut handler,
                )
                .await;
            (
                persisted_tier,
                persisted_sig,
                mid_gone,
                handler_first_iv,
                handler_second_iv,
                handler_visits,
                handler_changes,
                outcomes,
                report,
            )
        },
    )
    .0;

    assert_eq!(
        persisted_tier.as_deref(),
        Some("browser"),
        "Won::Navigation must persist revisit_meta.tier = browser"
    );
    assert!(
        persisted_sig.as_deref().is_some_and(|s| !s.is_empty()),
        "Won::Navigation must persist Page signature"
    );
    assert_eq!(
        mid_gone, 1,
        "404 revisit on Won::Navigation must set consecutive_gone = 1"
    );
    assert_eq!(
        skip_handler_calls.get(),
        2,
        "404/410 revisits on Won::Navigation must never invoke handler"
    );
    assert!(
        handler_visits >= 2 && handler_changes == 1,
        "on_unchanged: handler on Won::Navigation must record SameSignature (visits={handler_visits}, changes={handler_changes})"
    );
    assert!(
        handler_second_iv > handler_first_iv,
        "adaptive interval must grow after SameSignature on Won::Navigation: {handler_first_iv} -> {handler_second_iv}"
    );
    let nav_outcome = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["request"]["url"] == "https://race.test/nav-skip")
        .expect("nav-skip outcome");
    assert_eq!(nav_outcome["kind"], "gone", "{nav_outcome}");
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let winners = race_winners(&env, "race-nav-revisit");
    assert!(
        winners
            .iter()
            .any(|(label, winner)| label == "nav_skip" && winner == "browser"),
        "expected browser to win race for nav_skip: {winners:?}"
    );
    assert!(fetch_tiers.table_counts().is_empty());
}

/// Both `Won::First` and `Won::Navigation` populate `document` (and `Won::First`
/// populates `response_origin`) on `TierOutcome` so settlement sees:
/// - unparsable `Retry-After` headers (`crawl.retry_after_unparsable` event),
/// - redirected final-domain keying (`Retry-After` paces the redirected domain
///   rather than the original seed domain).
#[test]
fn tier_race_won_first_and_navigation_populate_document_for_retry_after_and_redirected_domain() {
    let env = TestEnv::new();
    let pages = Arc::new(RacingBrowserPages::new(
        move |url| match url {
            "https://first.test/redir-503" => ScriptedFetch {
                delay: Duration::from_millis(10),
                url: url.to_owned(),
                status: 302,
                headers: vec![(
                    "location".to_owned(),
                    "https://target-a.test/down".to_owned(),
                )],
                html: String::new(),
            },
            "https://target-a.test/down" => ScriptedFetch {
                delay: Duration::from_millis(10),
                url: url.to_owned(),
                status: 503,
                headers: vec![
                    ("content-type".to_owned(), "text/html".to_owned()),
                    ("retry-after".to_owned(), "20".to_owned()),
                ],
                html: "<html><body>Unavailable</body></html>".to_owned(),
            },
            "https://first.test/bad-ra" => ScriptedFetch {
                delay: Duration::from_millis(10),
                url: url.to_owned(),
                status: 503,
                headers: vec![
                    ("content-type".to_owned(), "text/html".to_owned()),
                    ("retry-after".to_owned(), "not-a-valid-date".to_owned()),
                ],
                html: "<html><body>Unavailable</body></html>".to_owned(),
            },
            "https://nav.test/redir-503" | "https://nav.test/bad-ra" => ScriptedFetch::html(
                url,
                Duration::from_secs(3),
                200,
                "<html><body>Slow</body></html>",
            ),
            _ => ScriptedFetch::html(
                url,
                Duration::from_millis(10),
                200,
                "<html><body>OK</body></html>",
            ),
        },
        move |url| match url {
            "https://nav.test/redir-503" => {
                let mut nav = ScriptedNav::html(
                    "https://target-b.test/down",
                    Duration::from_millis(50),
                    503,
                    "<html><body>Unavailable</body></html>",
                );
                nav.headers
                    .insert("retry-after".to_owned(), "20".to_owned());
                nav
            }
            "https://nav.test/bad-ra" => {
                let mut nav = ScriptedNav::html(
                    url,
                    Duration::from_millis(50),
                    503,
                    "<html><body>Unavailable</body></html>",
                );
                nav.headers
                    .insert("retry-after".to_owned(), "bogus-nav-ra".to_owned());
                nav
            }
            _ => ScriptedNav::html(
                url,
                Duration::from_millis(600),
                200,
                "<html><body>OK</body></html>",
            ),
        },
    ));
    let fetch_tiers = racing_tiers(Arc::clone(&pages));
    let engine = engine_with(fetch_tiers.clone());

    let seen: Rc<std::cell::RefCell<Vec<(String, Duration)>>> =
        Rc::new(std::cell::RefCell::new(Vec::new()));
    let origin_time: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let seen_c = Rc::clone(&seen);
    let origin_c = Rc::clone(&origin_time);
    let mut handler = move |params: &Value| {
        let url = params["crawl_request"]["url"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let now = Instant::now();
        let start = origin_c.get().unwrap_or_else(|| {
            origin_c.set(Some(now));
            now
        });
        seen_c
            .borrow_mut()
            .push((url.clone(), now.saturating_duration_since(start)));
        Reply::Records(vec![json!({ "url": url })])
    };

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "race-settlement-doc",
                        "seeds": [
                            { "url": "https://first.test/learn", "label": "page" },
                            { "url": "https://nav.test/learn", "label": "page" },
                            { "url": "https://target-a.test/learn", "label": "page" },
                            { "url": "https://target-b.test/learn", "label": "page" },
                        ],
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "handler": { "concurrency": 1 },
                                "scope": { "strategy": "all" },
                                "retry": { "max": 0 },
                            },
                            "fetch": { "tier": "auto", "tier_race": true, "http_from": "browser", "sample": { "count": 1 } },
                            "consent": { "handling": "off" },
                            "site_preferences": { "respect_robots_txt": false },
                            "politeness": {
                                "domain": { "concurrency": 2, "delay": 0 },
                                "retry_after": { "max": 60_000 },
                            },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": { "policy": { "kind": "never" } }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            // Wait for learning samples on all four domains (2 handler calls per sample).
            let _ = wait_idle_after_work(
                client,
                "race-settlement-doc",
                || seen.borrow().len() >= 8,
                &mut handler,
            )
            .await;

            // 1. Trigger redirected 503 with Retry-After: 20 on both Won::First and Won::Navigation.
            add_seed(
                client,
                "race-settlement-doc",
                "https://first.test/redir-503",
                "page",
                &mut handler,
            )
            .await;
            add_seed(
                client,
                "race-settlement-doc",
                "https://nav.test/redir-503",
                "page",
                &mut handler,
            )
            .await;

            let _ = wait_idle_after_work(
                client,
                "race-settlement-doc",
                || {
                    pages.fetch_count("https://target-a.test/down") >= 1
                        && pages.open_count("https://nav.test/redir-503") >= 1
                },
                &mut handler,
            )
            .await;

            // 2. Immediately enqueue peers on original domains (first.test, nav.test) AND
            //    redirected domains (target-a.test, target-b.test).
            //    Original domains must proceed quickly; redirected domains must wait >= 18s.
            let peer_t0 = Instant::now();
            origin_time.set(Some(peer_t0));
            seen.borrow_mut().clear();
            for url in [
                "https://first.test/peer",
                "https://nav.test/peer",
                "https://target-a.test/peer",
                "https://target-b.test/peer",
            ] {
                add_seed(client, "race-settlement-doc", url, "page", &mut handler).await;
            }

            let _ = wait_idle_after_work(
                client,
                "race-settlement-doc",
                || seen.borrow().len() >= 4,
                &mut handler,
            )
            .await;

            // 3. Trigger unparsable Retry-After on both Won::First and Won::Navigation.
            add_seed(
                client,
                "race-settlement-doc",
                "https://first.test/bad-ra",
                "page",
                &mut handler,
            )
            .await;
            add_seed(
                client,
                "race-settlement-doc",
                "https://nav.test/bad-ra",
                "page",
                &mut handler,
            )
            .await;

            let _ = wait_idle_after_work(
                client,
                "race-settlement-doc",
                || {
                    pages.fetch_count("https://first.test/bad-ra") >= 1
                        && pages.open_count("https://nav.test/bad-ra") >= 1
                },
                &mut handler,
            )
            .await;

            client
                .call(
                    "run.finish",
                    json!({ "run_id": "race-settlement-doc" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let notes = unparsable_retry_afters(&env, "race-settlement-doc");
    assert!(
        notes.iter().any(|n| n["retry_after"] == "not-a-valid-date"),
        "expected Won::First unparsable Retry-After note in request log: {notes:?}"
    );
    assert!(
        notes.iter().any(|n| n["retry_after"] == "bogus-nav-ra"),
        "expected Won::Navigation unparsable Retry-After note in request log: {notes:?}"
    );

    let times: BTreeMap<String, Duration> = seen.borrow().iter().cloned().collect();
    assert!(
        times["https://first.test/peer"] < Duration::from_secs(5),
        "original first.test domain must not inherit redirected target-a.test Retry-After: {times:?}"
    );
    assert!(
        times["https://nav.test/peer"] < Duration::from_secs(5),
        "original nav.test domain must not inherit redirected target-b.test Retry-After: {times:?}"
    );
    assert!(
        times["https://target-a.test/peer"] >= Duration::from_secs(18),
        "redirected target-a.test must be paced by Won::First Retry-After: 20: {times:?}"
    );
    assert!(
        times["https://target-b.test/peer"] >= Duration::from_secs(18),
        "redirected target-b.test must be paced by Won::Navigation Retry-After: 20: {times:?}"
    );
    assert!(fetch_tiers.table_counts().is_empty());
}

/// When `Won::Navigation` follows a redirect to a final URL already reached by
/// another request, `finish_opened_page` runs `check_browser_reached_page` and
/// `note_redirects`, closing the page and ending the request `skipped` with
/// `duplicate` without invoking the handler.
#[test]
fn tier_race_won_navigation_detects_duplicate_final_url_on_redirect() {
    let env = TestEnv::new();
    let pages = Arc::new(RacingBrowserPages::new(
        move |url| {
            if url.ends_with("/alias") {
                ScriptedFetch::html(
                    url,
                    Duration::from_secs(3),
                    200,
                    "<html><body>Slow fetch</body></html>",
                )
            } else {
                ScriptedFetch::html(
                    url,
                    Duration::from_millis(10),
                    200,
                    "<html><body><h1>Target</h1></body></html>",
                )
            }
        },
        move |url| {
            if url.ends_with("/alias") {
                let mut nav = ScriptedNav::html(
                    "https://race.test/target",
                    Duration::from_millis(50),
                    200,
                    "<html><body><h1>Target</h1></body></html>",
                );
                nav.redirect_chain.push(ResponseRedirect {
                    url: "https://race.test/alias".to_owned(),
                    status: 302,
                    refresh: false,
                });
                nav
            } else {
                ScriptedNav::html(
                    url,
                    Duration::from_millis(600),
                    200,
                    "<html><body><h1>Target</h1></body></html>",
                )
            }
        },
    ));
    let fetch_tiers = racing_tiers(Arc::clone(&pages));
    let engine = engine_with(fetch_tiers.clone());

    let handled_urls: Rc<std::cell::RefCell<Vec<String>>> =
        Rc::new(std::cell::RefCell::new(Vec::new()));
    let handled_c = Rc::clone(&handled_urls);
    let mut handler = move |params: &Value| {
        let url = params["crawl_request"]["url"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        handled_c.borrow_mut().push(url.clone());
        Reply::Records(vec![json!({ "url": url })])
    };

    let (outcomes, report) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "race-nav-dup",
                        "seeds": [{ "url": "https://race.test/target", "label": "page" }],
                        "settings": {
                            "crawl": {
                                "continuous": { "enabled": true },
                                "handler": { "concurrency": 1 },
                            },
                            "fetch": { "tier": "auto", "tier_race": true, "http_from": "browser", "sample": { "count": 1 } },
                            "consent": { "handling": "off" },
                            "site_preferences": { "respect_robots_txt": false },
                            "politeness": { "domain": { "concurrency": 2, "delay": 0 } },
                        },
                        "labels": {
                            "page": {
                                "settings": {
                                    "revisit": { "policy": { "kind": "never" } }
                                }
                            }
                        },
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");

            // Wait for /target (sample) to finish and enter VisitedStore.
            let _ = wait_idle_after_work(
                client,
                "race-nav-dup",
                || pages.open_count("https://race.test/target") >= 1,
                &mut handler,
            )
            .await;
            assert!(
                !handled_urls.borrow().is_empty(),
                "expected /target sample to run handler"
            );

            // Now race /alias -> redirects to /target via Won::Navigation.
            add_seed(
                client,
                "race-nav-dup",
                "https://race.test/alias",
                "page",
                &mut handler,
            )
            .await;

            let _ = wait_idle_after_work(
                client,
                "race-nav-dup",
                || pages.open_count("https://race.test/alias") >= 1,
                &mut handler,
            )
            .await;

            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "race-nav-dup" }),
                    &mut handler,
                )
                .await;
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "race-nav-dup" }),
                    &mut handler,
                )
                .await;
            (outcomes, report)
        },
    )
    .0;

    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert!(
        !handled_urls
            .borrow()
            .iter()
            .any(|u| u == "https://race.test/alias"),
        "duplicate redirected Won::Navigation must never invoke handler: {:?}",
        handled_urls.borrow()
    );
    let alias_outcome = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["request"]["url"] == "https://race.test/alias")
        .expect("alias outcome");
    assert_eq!(alias_outcome["kind"], "skipped", "{alias_outcome}");
    assert_eq!(alias_outcome["reason"], "duplicate", "{alias_outcome}");
    assert!(fetch_tiers.table_counts().is_empty());
}
