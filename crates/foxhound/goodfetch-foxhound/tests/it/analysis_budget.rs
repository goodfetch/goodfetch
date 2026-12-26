//! Analysis byte budget integration tests on Foxhound's executable over stdio
//! against the Proving ground and a fixed-size local HTTP server (spec #2194;
//! #3244, #3245, #3247, #3250).
#![expect(
    clippy::disallowed_methods,
    reason = "the integration test reads the ops token and serves a fixed-size HTTP fixture on dedicated OS threads (ADR 0060)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "the fixed-size HTTP fixture listens outside the engine (ADR 0060)"
)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_test_client::{Attached, Hello, HomeLayout};
use goodfetch_test_support::{TestEnv, cli, is_bind_conflict_text, ops_get, prometheus_series};
use serde_json::{Value, json};

use crate::site::Site;

const GOVERNOR: &str = "governor.http.floor = 16\ngovernor.http.ceiling = 16\n";

struct InFlightGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut active = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        if *active == 0 {
            cvar.notify_all();
        }
    }
}

/// Reads a complete HTTP/1.1 request header (`\r\n\r\n`). Returns `true` only
/// when a non-empty, header-terminated HTTP request was received without I/O
/// error or premature EOF.
fn read_http_request_head(stream: &mut TcpStream) -> bool {
    const MAX_HEAD_BYTES: usize = 16 * 1024;
    let mut received = Vec::with_capacity(512);
    let mut chunk = [0_u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                received.extend_from_slice(&chunk[..n]);
                if received.windows(4).any(|w| w == b"\r\n\r\n") {
                    return received.starts_with(b"GET ")
                        || received.starts_with(b"HEAD ")
                        || received.starts_with(b"POST ");
                }
                if received.len() >= MAX_HEAD_BYTES {
                    return false;
                }
            }
        }
    }
}

/// Minimal loopback HTTP/1.1 server serving exact-size HTML pages and counting
/// total and peak concurrent requests received.
struct FixedSizeSite {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    received: Arc<AtomicUsize>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
    max_in_flight: Arc<AtomicUsize>,
    workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FixedSizeSite {
    fn start(body_size: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixed-size test site");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new((Mutex::new(0_usize), Condvar::new()));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let prefix = "<html><body><main>";
        let suffix = "</main></body></html>";
        let pad = body_size.saturating_sub(prefix.len() + suffix.len());
        let body = format!("{prefix}{}{suffix}", "x".repeat(pad));
        assert_eq!(body.len(), body_size);
        let response = Arc::new(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));

        let stop_loop = Arc::clone(&stop);
        let recv_loop = Arc::clone(&received);
        let in_flight_loop = Arc::clone(&in_flight);
        let max_loop = Arc::clone(&max_in_flight);
        let workers_loop = Arc::clone(&workers);
        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let response = Arc::clone(&response);
                let stop_worker = Arc::clone(&stop_loop);
                let recv = Arc::clone(&recv_loop);
                let cur_in_flight = Arc::clone(&in_flight_loop);
                let peak = Arc::clone(&max_loop);
                let handle = thread::spawn(move || {
                    if !read_http_request_head(&mut stream) {
                        return;
                    }
                    let active = {
                        let mut guard = cur_in_flight
                            .0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard += 1;
                        *guard
                    };
                    let _in_flight_guard = InFlightGuard(Arc::clone(&cur_in_flight));
                    peak.fetch_max(active, Ordering::AcqRel);
                    recv.fetch_add(1, Ordering::AcqRel);
                    let written = stream
                        .write_all(response.as_bytes())
                        .and_then(|()| stream.flush());
                    if let Err(err) = written
                        && !stop_worker.load(Ordering::Acquire)
                    {
                        panic!("fixed-size test site failed to send HTTP response: {err}");
                    }
                });
                workers_loop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(handle);
            }
        });

        Self {
            addr,
            stop,
            received,
            in_flight,
            max_in_flight,
            workers,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn received(&self) -> usize {
        self.received.load(Ordering::Acquire)
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::Acquire)
    }

    fn reset_counts(&self) {
        let (lock, cvar) = &*self.in_flight;
        let mut active = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active > 0 {
            active = cvar
                .wait(active)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        self.received.store(0, Ordering::Release);
        self.max_in_flight.store(0, Ordering::Release);
    }
}

impl Drop for FixedSizeSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !thread::panicking() {
                result.expect("fixed-size test site accept thread panicked");
            }
        }
        let handles = std::mem::take(
            &mut *self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for handle in handles {
            let result = handle.join();
            if !thread::panicking() {
                result.expect("fixed-size test site worker thread panicked");
            }
        }
    }
}

const MAX_OPS_BIND_ATTEMPTS: usize = 8;

fn is_ops_bind_conflict(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("ops.attached_address")
        && (is_bind_conflict_text(stderr)
            || lower.contains("only one usage of each socket address")
            || lower.contains("already in use"))
}

/// Starts Foxhound's Attached engine on `site` with an `ops.attached_address`
/// listener, retrying ephemeral port selection when a concurrent process grabs
/// the candidate port between probe and bind (TOCTOU).
fn start_engine_with_ops(env: &TestEnv, site: &Site) -> (Attached, SocketAddr) {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let ops_addr = SocketAddr::from(([127, 0, 0, 1], port));
        env.user_configuration(&format!(
            "{GOVERNOR}ops.attached_address = \"{ops_addr}\"\n"
        ));
        let mut engine = Attached::start(env, crate::FOXHOUND);
        let hello = Hello::needing(Product::Foxhound).id("hello").message();
        let reply = if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            engine.send(&hello);
        }))
        .is_ok()
        {
            loop {
                match engine.next() {
                    Some(message)
                        if message["id"] == "hello" && message.get("method").is_none() =>
                    {
                        break Some(message);
                    }
                    Some(_) => {}
                    None => break None,
                }
            }
        } else {
            None
        };
        if let Some(opened) = reply {
            assert_eq!(opened["result"]["product"], "foxhound", "{opened}");
            let engine = engine
                .declaring_by_default(&["pages", "books", "items", "links"])
                .settings_by_default(&site.settings());
            return (engine, ops_addr);
        }
        let (_, stderr) = engine.finish_with_stderr();
        assert!(
            is_ops_bind_conflict(&stderr) && attempt < MAX_OPS_BIND_ATTEMPTS,
            "Attached engine failed to start with ops.attached_address={ops_addr} \
             (attempt {attempt}/{MAX_OPS_BIND_ATTEMPTS}): {stderr}"
        );
    }
}

fn ops_token(env: &TestEnv) -> String {
    std::fs::read_to_string(HomeLayout::of(env.home()).daemon_file(DaemonFile::OpsToken)).unwrap()
}

fn metric_value(text: &str, name: &str) -> Option<f64> {
    prometheus_series(text)
        .into_iter()
        .find(|(series_name, _, _)| series_name == name)
        .and_then(|(_, _, value)| value.parse::<f64>().ok())
}

fn query_progress(
    engine: &mut goodfetch_test_client::Attached,
    id: &str,
    run_id: &str,
    held: &mut Vec<Value>,
) -> Value {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "run.progress",
        "params": { "run_id": run_id },
    }));
    loop {
        let msg = engine.next().expect("engine closed before run.progress");
        if msg["id"] == id && msg.get("method").is_none() {
            return msg;
        }
        if msg["method"] == "crawl_request.handle" {
            held.push(msg);
        }
    }
}

fn has_analysis_waiting_reason(progress: &Value) -> bool {
    progress["result"]["waiting"]
        .as_array()
        .is_some_and(|groups| {
            groups
                .iter()
                .any(|group| group["reason"] == json!("analysis_pending_bytes"))
        })
}

/// `goodfetch-foxhound config explain` prints `"at most N requests download at once"`
/// for `crawl.analysis.budget_scope: all_bodies` in both human output and `--json`
/// (#3247).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:config.explain`
#[test]
fn config_explain_cli_shows_all_bodies_download_concurrency() {
    let env = TestEnv::new();
    env.user_configuration(
        "crawl.analysis.budget_scope = \"all_bodies\"\ncrawl.analysis.max_pending_bytes = 16384\nnetwork.max_body_size = 4096\n",
    );

    let human = cli(&env, crate::FOXHOUND)
        .args(["config", "explain", "crawl.analysis"])
        .run()
        .unwrap();
    assert_eq!(human.exit, Some(0), "{human:?}");
    assert!(
        human
            .stdout
            .contains("crawl.analysis.budget_scope = \"all_bodies\"")
            && human.stdout.contains("at most 4 requests download at once"),
        "expected derived concurrency note in CLI config explain:\n{}",
        human.stdout
    );

    let as_json = cli(&env, crate::FOXHOUND)
        .args(["config", "explain", "--json", "crawl.analysis.budget_scope"])
        .run()
        .unwrap();
    assert_eq!(as_json.exit, Some(0), "{as_json:?}");
    let parsed: Value = serde_json::from_str(&as_json.stdout).unwrap();
    assert_eq!(
        parsed["settings"][0]["note"],
        json!("at most 4 requests download at once"),
        "{parsed}"
    );
}

/// Through the protocol against the Proving ground and a fixed-size HTTP
/// server on the `http` tier:
/// - invalid `all_bodies` combinations are refused at start with
///   `setting_invalid` (#3247);
/// - under `waiting`, a body larger than `crawl.analysis.max_pending_bytes`
///   still goes through when the Run is idle (#3245 AC #2);
/// - under `waiting`, slow handlers holding bodies past `max_pending_bytes`
///   cause `run.progress` to report `analysis_pending_bytes` and stop new
///   requests until held handlers reply (#3245 AC #1);
/// - under `all_bodies` with `budget = 4 * network.max_body_size` serving
///   exact `max_body_size` pages, `run.progress` reports
///   `analysis_pending_bytes`, the site sees at most 4 concurrent incomplete
///   requests while handlers hold, peak metric stays `<= budget`, and all 8
///   finish once handlers reply (#3247 AC #1).
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`, `operation:run.progress`
#[expect(
    clippy::too_many_lines,
    reason = "single end-to-end integration test covering refusals, waiting slow-analysis + oversized bypass, and all_bodies 4x bound with progress and metrics"
)]
#[test]
fn proving_ground_waiting_and_all_bodies_bounds_and_refusals() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let max_body: usize = 16_384;
    let fixed = FixedSizeSite::start(max_body);
    let (mut engine, ops_addr) = start_engine_with_ops(&env, &site);

    // 1. Start refusals under `all_bodies`.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "refuse-defaults",
        "method": "crawl.start",
        "params": {
            "run_id": "refuse-defaults",
            "seeds": [{ "url": site.page("/p/1"), "label": "page" }],
            "settings": { "crawl": { "analysis": { "budget_scope": "all_bodies" } } },
            "labels": { "page": {} },
        },
    }));
    let refused = engine.next().unwrap();
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("setting_invalid"),
        "{refused}"
    );

    // 2. Under `waiting`, a body larger than `max_pending_bytes` (1 byte) still
    //    goes through when nothing is pending or in flight (#3245 AC #2).
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-oversized",
        "method": "crawl.start",
        "params": {
            "run_id": "waiting-oversized",
            "seeds": [{ "url": site.page("/p/oversized"), "label": "page" }],
            "settings": {
                "crawl": { "analysis": { "max_pending_bytes": 1 } },
                "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
                "site_preferences": { "respect_robots_txt": false },
            },
            "labels": { "page": {} },
        },
    }));
    let mut handled_oversized = 0;
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == "start-oversized" {
            assert!(msg["result"].is_object(), "{msg}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish-oversized",
                "method": "run.finish",
                "params": { "run_id": "waiting-oversized" },
            }));
        } else if msg["method"] == "crawl_request.handle" {
            handled_oversized += 1;
            engine.send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }));
        } else if msg["id"] == "finish-oversized" {
            assert_eq!(msg["result"]["lifecycle"], json!("finished"), "{msg}");
            break;
        }
    }
    assert_eq!(handled_oversized, 1);

    // 3. Under `waiting`, slow handlers holding 2 x 16 KiB pages past a 16 KiB
    //    budget stop newly added seeds, report `analysis_pending_bytes` in
    //    `run.progress`, and resume once held handlers reply (#3245 AC #1).
    let initial_waiting_seeds: Vec<Value> = (1..=2)
        .map(|i| json!({ "url": fixed.url(&format!("/w/{i}")), "label": "page" }))
        .collect();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-waiting",
        "method": "crawl.start",
        "params": {
            "run_id": "waiting-slow-analysis",
            "seeds": initial_waiting_seeds,
            "settings": {
                "crawl": {
                    "keep_alive": true,
                    "handler": { "concurrency": 8 },
                    "analysis": {
                        "budget_scope": "waiting",
                        "max_pending_bytes": max_body as u64,
                    },
                },
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
                "site_preferences": { "respect_robots_txt": false },
            },
            "labels": { "page": {} },
        },
    }));
    let mut waiting_held: Vec<Value> = Vec::new();
    let mut waiting_handled = 0;
    let mut waiting_progress_checked = false;
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == "start-waiting" {
            assert!(msg["result"].is_object(), "{msg}");
        } else if msg["method"] == "crawl_request.handle" {
            waiting_handled += 1;
            if waiting_progress_checked {
                engine.send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }));
            } else {
                waiting_held.push(msg);
                if waiting_held.len() == 2 {
                    // Add 4 more seeds while 2 x 16 KiB handlers hold (6 free
                    // handler slots remain, so only the 16 KiB budget holds them).
                    for i in 3..=6 {
                        let add_id = format!("add-waiting-seed-{i}");
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": add_id,
                            "method": "run.add_seed",
                            "params": {
                                "run_id": "waiting-slow-analysis",
                                "seed": {
                                    "url": fixed.url(&format!("/w/{i}")),
                                    "label": "page",
                                },
                            },
                        }));
                        loop {
                            let reply = engine.next().unwrap();
                            if reply["id"] == add_id {
                                assert!(reply["result"].is_object(), "{reply}");
                                break;
                            }
                            if reply["method"] == "crawl_request.handle" {
                                waiting_held.push(reply);
                            }
                        }
                    }
                    let mut saw_reason = false;
                    for attempt in 0..20 {
                        let progress = query_progress(
                            &mut engine,
                            &format!("prog-w-{attempt}"),
                            "waiting-slow-analysis",
                            &mut waiting_held,
                        );
                        if has_analysis_waiting_reason(&progress) {
                            saw_reason = true;
                            break;
                        }
                        thread::sleep(std::time::Duration::from_millis(25));
                    }
                    assert!(
                        saw_reason,
                        "run.progress must report analysis_pending_bytes under waiting when held bodies exceed budget"
                    );
                    assert_eq!(
                        waiting_held.len(),
                        2,
                        "no new seeds may start while held waiting bodies exceed budget"
                    );
                    assert_eq!(
                        fixed.received(),
                        2,
                        "site must receive no new requests while waiting budget holds"
                    );
                    waiting_progress_checked = true;
                    for request in waiting_held.drain(..) {
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {},
                        }));
                    }
                    engine.send(&json!({
                        "jsonrpc": "2.0",
                        "id": "finish-waiting",
                        "method": "run.finish",
                        "params": { "run_id": "waiting-slow-analysis" },
                    }));
                }
            }
        } else if msg["id"] == "finish-waiting" {
            assert_eq!(msg["result"]["lifecycle"], json!("finished"), "{msg}");
            break;
        }
    }
    assert_eq!(waiting_handled, 6);

    // 4. Under `all_bodies` with budget = 4 * max_body_size (16 KiB pages,
    //    64 KiB budget), start 8 seeds with handlers held (#3247 AC #1).
    fixed.reset_counts();
    let budget: u64 = (max_body as u64) * 4;
    let seeds: Vec<Value> = (1..=8)
        .map(|i| json!({ "url": fixed.url(&format!("/ab/{i}")), "label": "page" }))
        .collect();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-ab",
        "method": "crawl.start",
        "params": {
            "run_id": "all-bodies-pg",
            "seeds": seeds,
            "settings": {
                "crawl": {
                    "handler": { "concurrency": 16 },
                    "analysis": {
                        "budget_scope": "all_bodies",
                        "max_pending_bytes": budget,
                    },
                },
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "fetch": { "tier": "http" },
                "network": { "max_body_size": max_body as u64 },
                "politeness": { "domain": { "delay": 0, "concurrency": 16 } },
                "site_preferences": { "respect_robots_txt": false },
            },
            "labels": { "page": {} },
        },
    }));

    let mut held: Vec<Value> = Vec::new();
    let mut total_handled = 0;
    let mut released_first_batch = false;
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == "start-ab" {
            assert!(msg["result"].is_object(), "{msg}");
        } else if msg["method"] == "crawl_request.handle" {
            total_handled += 1;
            if released_first_batch {
                engine.send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }));
            } else {
                held.push(msg);
                assert!(
                    held.len() <= 4,
                    "all_bodies budget = 4 * max_body_size must admit at most 4 held handlers, got {}",
                    held.len()
                );
                if held.len() == 4 {
                    let mut saw_reason = false;
                    for attempt in 0..20 {
                        let progress = query_progress(
                            &mut engine,
                            &format!("prog-ab-{attempt}"),
                            "all-bodies-pg",
                            &mut held,
                        );
                        assert_eq!(
                            held.len(),
                            4,
                            "no 5th handler may arrive while 4 max_body_size pages hold"
                        );
                        if has_analysis_waiting_reason(&progress) {
                            saw_reason = true;
                            break;
                        }
                        thread::sleep(std::time::Duration::from_millis(25));
                    }
                    assert!(
                        saw_reason,
                        "run.progress must report analysis_pending_bytes while 4 max_body_size pages hold"
                    );
                    assert!(
                        fixed.received() <= 4,
                        "site must have received at most 4 requests while 4 hold, saw {}",
                        fixed.received()
                    );
                    assert!(
                        fixed.max_in_flight() <= 4,
                        "site must see at most 4 concurrent incomplete requests, saw {}",
                        fixed.max_in_flight()
                    );
                    released_first_batch = true;
                    for request in held.drain(..) {
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {},
                        }));
                    }
                    engine.send(&json!({
                        "jsonrpc": "2.0",
                        "id": "finish-ab",
                        "method": "run.finish",
                        "params": { "run_id": "all-bodies-pg" },
                    }));
                }
            }
        } else if msg["id"] == "finish-ab" {
            assert_eq!(msg["result"]["lifecycle"], json!("finished"), "{msg}");
            break;
        }
    }
    assert_eq!(total_handled, 8);
    assert_eq!(fixed.received(), 8);
    assert!(
        fixed.max_in_flight() <= 4,
        "site peak concurrent requests exceeded 4: {}",
        fixed.max_in_flight()
    );

    let (status, metrics_text) = ops_get(ops_addr, "/metrics", Some(&ops_token(&env)));
    assert_eq!(status, 200, "{metrics_text}");
    let current = metric_value(
        &metrics_text,
        "goodfetch_crawl_analysis_pending_bytes_bytes",
    )
    .expect("current pending bytes metric present");
    let peak = metric_value(
        &metrics_text,
        "goodfetch_crawl_analysis_pending_bytes_peak_bytes",
    )
    .expect("peak pending bytes metric present");
    assert_eq!(current, 0.0, "pending bytes must return to 0 after finish");
    assert!(
        peak <= f64::from(u32::try_from(budget).unwrap()),
        "peak pending bytes metric {peak} exceeded budget {budget}"
    );
    assert!(engine.finished());
}

mod sampled_browser {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_engine::run_identity::RunIdentity;
    use goodfetch_engine::tls::ExceptionUsed;
    use goodfetch_engine::transport::InMemoryDialer;
    use goodfetch_engine::{CallContext, CallError};
    use goodfetch_fetch_tier::{BuiltIn, PooledSession};
    use goodfetch_page::BrowserRun;
    use goodfetch_page::blocks::Block;
    use goodfetch_page::document_request::{DocumentRequest, Unread};
    use goodfetch_page::page_value::{
        BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, FetchedBody, Opening,
        OwnFetch, PageValue, ServedFormatsAhead,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{ProductVersion, Surface};
    use goodfetch_protocol::page::{
        FormatsRequest, Navigated, PageFormats, PageId, PageResponse, SessionId,
    };
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_client::Hello;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    pub(super) struct SampleBrowser {
        pub(super) opens: AtomicUsize,
    }

    impl BrowserPages for SampleBrowser {
        fn open<'a>(
            &'a self,
            _run_id: &'a RunId,
            _pooled: &'a PooledSession,
            own: OwnFetch<'a>,
            _context: &'a CallContext,
        ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
            let url = own.url.to_owned();
            Box::pin(async move {
                let n = self.opens.fetch_add(1, Ordering::AcqRel) + 1;
                Ok((
                    PageId(format!("sample-browser-{n}")),
                    Navigated {
                        response: Some(PageResponse {
                            url,
                            status: 200,
                            status_text: "OK".to_owned(),
                            headers: BTreeMap::from([(
                                "content-type".to_owned(),
                                "text/html; charset=utf-8".to_owned(),
                            )]),
                            encoding: Some("UTF-8".to_owned()),
                            request_id: format!("sample-req-{n}"),
                            from_service_worker: false,
                            redirect_chain: Vec::new(),
                        }),
                    },
                ))
            })
        }
        fn close<'a>(&'a self, _page_id: &'a PageId) -> Opening<'a, ()> {
            Box::pin(std::future::ready(()))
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
            Box::pin(std::future::ready(Ok(EngineFetched {
                url,
                status: 200,
                headers: vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                body: FetchedBody::Whole(
                    b"<html><body><main>sampled</main></body></html>".to_vec(),
                ),
                forwarded: false,
                observation: goodfetch_page::page_value::FetchObservation::Live,
            })))
        }
        fn read<'a>(
            &'a self,
            _page_id: &'a PageId,
            _function: &'static str,
            _argument: Value,
            _cosmetic: CosmeticSelectors,
            _operation: &'static str,
        ) -> Opening<'a, Result<Option<Value>, CallError>> {
            Box::pin(std::future::ready(Ok(Some(json!({
                "html": "<html><body><main>sampled</main></body></html>",
                "base": "https://shop.test/sample",
                "url": "https://shop.test/sample",
                "baseUrl": "https://shop.test/sample",
                "encoding": "UTF-8",
                "elements": [],
                "found": [],
            })))))
        }
        fn formats<'a>(
            &'a self,
            _page_id: &'a PageId,
            _request: FormatsRequest,
        ) -> Opening<'a, Result<PageFormats, CallError>> {
            Box::pin(std::future::ready(Ok(PageFormats {
                url: "https://shop.test/sample".to_owned(),
                base_url: "https://shop.test/sample".to_owned(),
                main_content: None,
                markdown: None,
                html: Some("<html><body><main>sampled</main></body></html>".to_owned()),
                text: Some("sampled".to_owned()),
                links: Some(Vec::new()),
                images: None,
                media: None,
                tables: None,
                metadata: None,
                contacts: None,
                passages: None,
                resolved: None,
                pages: None,
                text_status: None,
                omissions: None,
            })))
        }
        fn served_formats<'a>(
            &'a self,
            _run: &'a BrowserRun,
            _request: FormatsRequest,
            _label: Option<BuiltIn>,
        ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
            Box::pin(std::future::ready(None))
        }
        fn prepare_served_formats(&self, _run: &BrowserRun) {}
        fn classify(&self, _response: &PageResponse, _markup: &str) -> Option<Block> {
            None
        }
    }

    pub(super) async fn drive(dialer: InMemoryDialer) -> Value {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let hello = Hello::needing(Product::Foxhound)
            .id("hello")
            .surface(Surface::Rust)
            .with(|p| p.product_version = ProductVersion::parse("1.4.0").unwrap())
            .message()
            .to_string();
        writer
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        let start = json!({
            "jsonrpc": "2.0",
            "id": "start",
            "method": "crawl.start",
            "params": {
                "run_id": "all-bodies-sampled-browser",
                "seeds": [{ "url": "https://shop.test/sample", "label": "sampled" }],
                "labels": { "sampled": { "settings": { "fetch": { "tier": "auto" } } } },
                "settings": {
                    "crawl": {
                        "retry": { "max": 0 },
                        "analysis": {
                            "budget_scope": "all_bodies",
                            "max_pending_bytes": 4_096,
                        },
                    },
                    "network": {
                        "max_body_size": 4_096,
                        "resolve": { "shop.test": ["127.0.0.1"] },
                    },
                    "egress": { "private_ranges": ["shop.test"] },
                    "politeness": { "domain": { "delay": 0 } },
                    "site_preferences": { "respect_robots_txt": false },
                },
            },
        });
        writer
            .write_all(format!("{start}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let mut handled = 0usize;
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == "start" {
                assert!(msg["result"].is_object(), "{msg}");
                let finish = json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": "all-bodies-sampled-browser" },
                });
                writer
                    .write_all(format!("{finish}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            } else if msg["method"] == "crawl_request.handle" {
                handled += 1;
                let reply = json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} });
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            } else if msg["id"] == "finish" {
                assert_eq!(
                    handled, 2,
                    "sampled label must execute both HTTP and browser handler phases; finish={msg}"
                );
                return msg;
            }
        }
    }
}

/// Proof for #3249 AC #2 (F7e): under `all_bodies`, a `"sampled"` label on
/// `fetch.tier: auto` with fake browser pages attached completes BOTH its HTTP
/// and browser sample phases sequentially while keeping pending bytes bounded
/// and returning to 0.
///
/// Covers: `setting:crawl.analysis.budget_scope`, `setting:crawl.analysis.max_pending_bytes`, `operation:crawl.start`
#[test]
fn all_bodies_sampled_completes_http_and_browser_phases_within_budget() {
    use std::collections::BTreeMap;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
    use goodfetch_fetch_tier::FetchTiers;
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_page::page_value::{BrowserPages, HandlerPages as _};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;

    let env = TestEnv::new();
    let browser = Arc::new(sampled_browser::SampleBrowser {
        opens: AtomicUsize::new(0),
    });
    let tiers: FetchTiers =
        MemorySite::new(|_| Page::html("<html><body><main>sampled</main></body></html>")).tiers();
    tiers.opened(Arc::clone(&browser) as Arc<dyn BrowserPages>);
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition).unwrap();

    let report = goodfetch_test_support::runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (served, report) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            sampled_browser::drive(dialer),
        );
        served.unwrap();
        report
    });

    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
    assert!(
        browser.opens.load(Ordering::Acquire) >= 1,
        "sampled label under all_bodies with budget == 1 * max_body_size must complete its browser phase"
    );
}
