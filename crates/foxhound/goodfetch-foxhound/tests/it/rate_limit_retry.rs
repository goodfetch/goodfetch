//! End-to-end verification for `crawl.retry.rate_limit`, Bug 1 (AB-BA redirect
//! permit release at concurrency 1), Bug 2 (answering-domain 429 + `Retry-After`
//! across sharing Runs), Bug 3 (cut 429 retaining trusted wait while failing as
//! `response_truncated`), durable batch proof (`rate_limit_retry_unproved`), and
//! redirect/robots invariants (Spec #4754 / #4851).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests run a loopback HTTP fixture and inspect engine RPC replies"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests run an in-process loopback HTTP fixture"
)]

use std::collections::{BTreeMap, HashMap};
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use goodfetch_test_client::Attached;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use crate::{attached, attached_with};

#[derive(Clone, Debug)]
struct ObservedRequest {
    method: String,
    host: String,
    path: String,
    headers: BTreeMap<String, String>,
}

struct RateLimitFixture {
    addr: String,
    port: u16,
    seen: Arc<Mutex<Vec<ObservedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RateLimitFixture {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let addr = local.to_string();
        let port = local.port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let abba_barrier = Arc::new(Barrier::new(2));
        let stop = Arc::new(AtomicBool::new(false));

        let seen_bg = Arc::clone(&seen);
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while let Ok((stream, _)) = listener.accept() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let seen_c = Arc::clone(&seen_bg);
                let hits_c = Arc::clone(&hits_bg);
                let barrier_c = Arc::clone(&abba_barrier);
                workers.push(thread::spawn(move || {
                    handle_connection(stream, port, &seen_c, &hits_c, &barrier_c);
                }));
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        Self {
            addr,
            port,
            seen,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }

    fn snapshot(&self) -> Vec<ObservedRequest> {
        self.seen.lock().unwrap().clone()
    }

    fn count(&self, host: &str, path: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|req| req.host == host && req.path == path)
            .count()
    }
}

impl Drop for RateLimitFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: std::net::TcpStream,
    port: u16,
    seen: &Mutex<Vec<ObservedRequest>>,
    hits: &Mutex<HashMap<String, usize>>,
    abba_barrier: &Barrier,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0_u8; 8192];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let raw = String::from_utf8_lossy(&buf[..n]);
    let mut lines = raw.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let host_raw = headers.get("host").cloned().unwrap_or_default();
    let host = host_raw
        .split(':')
        .next()
        .unwrap_or(&host_raw)
        .to_ascii_lowercase();

    seen.lock().unwrap().push(ObservedRequest {
        method,
        host: host.clone(),
        path: path.clone(),
        headers,
    });

    let hit = {
        let mut map = hits.lock().unwrap();
        let entry = map.entry(format!("{host}{path}")).or_insert(0);
        *entry += 1;
        *entry
    };

    if path == "/robots.txt" && host == "robots503.test" {
        let resp =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }

    if let Some((prefix, rest)) = path.strip_prefix("/chain-").and_then(|s| s.split_once('/'))
        && let Ok(remaining) = rest.parse::<usize>()
    {
        if remaining > 0 {
            let next = remaining - 1;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{host}:{port}/chain-{prefix}/{next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        } else {
            let body = "<html><body><h1>chain-done</h1></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        let _ = stream.flush();
        return;
    }

    match path.as_str() {
        "/once-429" | "/once-429-disabled" | "/once-429-unproved" | "/retry-max-0" => {
            if hit == 1 {
                let body = "<html><body>throttled</body></html>";
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let body = format!("<html><body><h1>recovered {path}</h1></body></html>");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
        "/always-429" | "/post-429" | "/rewritten-429" | "/handled-429" | "/handled-429-pass" => {
            let body = "<html><body><h1>429-body</h1></body></html>";
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/post-302-429" => {
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{host}:{port}/rewritten-429\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/cut-429" => {
            let partial = b"<html><body>cut429";
            let head = "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/html; charset=utf-8\r\nRetry-After: 3600\r\nContent-Length: 500\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(partial);
        }
        "/abba-a" => {
            // Wait until both lead hops (a->b and b->a) are in flight concurrently.
            abba_barrier.wait();
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://abba-b.test:{port}/abba-b-done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/abba-b" => {
            abba_barrier.wait();
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://abba-a.test:{port}/abba-a-done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/redir-to-429" => {
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://answering-site.test:{port}/long-429\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/long-429" => {
            let body = "<html><body>long-429</body></html>";
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/auth-redirect" => {
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://auth-b.test:{port}/auth-check\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        other => {
            let body = format!("<html><body><h1>ok {other}</h1></body></html>");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    }
    let _ = stream.flush();
}

fn resolve_map(hosts: &[&str]) -> Value {
    let mut map = serde_json::Map::new();
    for host in hosts {
        map.insert((*host).to_owned(), json!(["127.0.0.1"]));
    }
    Value::Object(map)
}

fn private_ranges(hosts: &[&str]) -> Value {
    let mut list: Vec<Value> = hosts.iter().map(|h| json!(h)).collect();
    list.push(json!("127.0.0.1/32"));
    Value::Array(list)
}

fn base_settings(hosts: &[&str], extra: Value) -> Value {
    let mut base = json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "network": { "resolve": resolve_map(hosts) },
        "egress": { "private_ranges": private_ranges(hosts) },
        "politeness": {
            "domain": { "delay": 0, "concurrency": 4 },
            "backoff": { "initial": 10, "max": 20 },
            "sharing": "run",
        },
        "crawl": { "retry": { "max": 1, "rate_limit": true } },
        "site_preferences": { "respect_robots_txt": false },
    });
    if let (Some(base_obj), Some(extra_obj)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            base_obj.insert(k.clone(), v.clone());
        }
    }
    base
}

fn code_free_run(
    engine: &mut Attached,
    run_id: &str,
    seeds: &[Value],
    settings: &Value,
) -> (Value, Vec<Value>) {
    let started = engine.call(
        &format!("start-{run_id}"),
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "labels": { "page": {} },
            "datasets": [],
            "extraction": {
                "formats": { "markdown": true },
                "follow": "none",
            },
            "settings": settings,
        }),
        &mut |_| None,
    );
    assert!(
        started.get("result").is_some(),
        "crawl.start {run_id}: {started}"
    );
    let finished = engine.call(
        &format!("finish-{run_id}"),
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let outcomes = engine.call(
        &format!("outcomes-{run_id}"),
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let outcome_list = outcomes["result"]["outcomes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    (finished, outcome_list)
}

fn outcome_for<'a>(outcomes: &'a [Value], url: &str) -> &'a Value {
    outcomes
        .iter()
        .rfind(|o| o["request"]["url"].as_str() == Some(url))
        .unwrap_or_else(|| panic!("missing outcome for {url}: {outcomes:?}"))
}

/// Verifies `crawl.retry.rate_limit` default-off behavior, one-time recovery
/// for a plain document GET 429, rejection of a second 429, `crawl.retry.max: 0`,
/// POST & 302-rewritten POST, `crawl.handle_statuses: [429]`, cut 429 retaining
/// its trusted `Retry-After` wait while failing as `response_truncated`, and
/// handler-only `blocked(rate_limit)` rejection (Spec #4754 / #4851).
#[test]
fn rate_limit_retry_recovers_plain_get_429_and_enforces_qualifications() {
    let fixture = RateLimitFixture::start();
    let hosts = ["rl.example.test", "cut.example.test"];
    let env = TestEnv::new();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |_| {});

    // 1. Default (`crawl.retry.rate_limit` omitted -> false): 429 stays blocked, 1 request.
    let disabled_url = fixture.url("rl.example.test", "/once-429-disabled");
    let (fin_dis, out_dis) = code_free_run(
        &mut engine,
        "rl-disabled",
        &[json!({ "url": disabled_url, "label": "page" })],
        &base_settings(&hosts, json!({ "crawl": { "retry": { "max": 2 } } })),
    );
    assert_eq!(fin_dis["result"]["lifecycle"], "finished", "{fin_dis}");
    let o_dis = outcome_for(&out_dis, &disabled_url);
    assert_eq!(o_dis["kind"], "blocked", "{o_dis}");
    assert_eq!(o_dis["cause"], "rate_limit", "{o_dis}");
    assert_eq!(fixture.count("rl.example.test", "/once-429-disabled"), 1);

    // 2. Enabled: plain GET 429 recovers once; 2nd 429 ends blocked; POST & rewritten POST rejected.
    let once_url = fixture.url("rl.example.test", "/once-429");
    let always_url = fixture.url("rl.example.test", "/always-429");
    let post_url = fixture.url("rl.example.test", "/post-429");
    let post_redir_url = fixture.url("rl.example.test", "/post-302-429");
    let (fin_en, out_en) = code_free_run(
        &mut engine,
        "rl-enabled",
        &[
            json!({ "url": once_url, "label": "page" }),
            json!({ "url": always_url, "label": "page" }),
            json!({ "url": post_url, "label": "page", "method": "POST" }),
            json!({ "url": post_redir_url, "label": "page", "method": "POST" }),
        ],
        &base_settings(&hosts, json!({})),
    );
    assert_eq!(fin_en["result"]["lifecycle"], "finished", "{fin_en}");

    let o_once = outcome_for(&out_en, &once_url);
    assert_eq!(o_once["kind"], "succeeded", "{o_once}");
    assert_eq!(o_once["attempts"], 2, "{o_once}");
    assert_eq!(fixture.count("rl.example.test", "/once-429"), 2);

    let o_always = outcome_for(&out_en, &always_url);
    assert_eq!(o_always["kind"], "blocked", "{o_always}");
    assert_eq!(o_always["cause"], "rate_limit", "{o_always}");
    assert_eq!(fixture.count("rl.example.test", "/always-429"), 2);

    let o_post = outcome_for(&out_en, &post_url);
    assert_eq!(o_post["kind"], "blocked", "{o_post}");
    assert_eq!(fixture.count("rl.example.test", "/post-429"), 1);

    let o_post_redir = outcome_for(&out_en, &post_redir_url);
    assert_eq!(o_post_redir["kind"], "blocked", "{o_post_redir}");
    assert_eq!(fixture.count("rl.example.test", "/post-302-429"), 1);
    assert_eq!(fixture.count("rl.example.test", "/rewritten-429"), 1);

    // 3. `crawl.retry.max: 0` grants zero retries even with `crawl.retry.rate_limit: true`.
    let max0_url = fixture.url("rl.example.test", "/retry-max-0");
    let (fin_m0, out_m0) = code_free_run(
        &mut engine,
        "rl-max0",
        &[json!({ "url": max0_url, "label": "page" })],
        &base_settings(
            &hosts,
            json!({ "crawl": { "retry": { "max": 0, "rate_limit": true } } }),
        ),
    );
    assert_eq!(fin_m0["result"]["lifecycle"], "finished", "{fin_m0}");
    assert_eq!(outcome_for(&out_m0, &max0_url)["kind"], "blocked");
    assert_eq!(fixture.count("rl.example.test", "/retry-max-0"), 1);

    // 4. `crawl.handle_statuses: [429]` excludes 429 from `crawl.retry.rate_limit`
    //    (both with default block classification on, and with `block_classification: false`
    //    where the 429 reaches the handler and succeeds).
    let handled_url = fixture.url("rl.example.test", "/handled-429");
    let (fin_h429, out_h429) = code_free_run(
        &mut engine,
        "rl-handled-429",
        &[json!({ "url": handled_url, "label": "page" })],
        &base_settings(
            &hosts,
            json!({
                "crawl": {
                    "retry": { "max": 1, "rate_limit": true },
                    "handle_statuses": [429],
                }
            }),
        ),
    );
    assert_eq!(fin_h429["result"]["lifecycle"], "finished", "{fin_h429}");
    assert_eq!(outcome_for(&out_h429, &handled_url)["kind"], "blocked");
    assert_eq!(fixture.count("rl.example.test", "/handled-429"), 1);

    let handled_pass_url = fixture.url("rl.example.test", "/handled-429-pass");
    let (fin_h429_pass, out_h429_pass) = code_free_run(
        &mut engine,
        "rl-handled-429-pass",
        &[json!({ "url": handled_pass_url, "label": "page" })],
        &base_settings(
            &hosts,
            json!({
                "fetch": { "strict_http": true, "block_classification": false },
                "crawl": {
                    "retry": { "max": 1, "rate_limit": true },
                    "handle_statuses": [429],
                }
            }),
        ),
    );
    assert_eq!(
        fin_h429_pass["result"]["lifecycle"], "finished",
        "{fin_h429_pass}"
    );
    assert_eq!(
        outcome_for(&out_h429_pass, &handled_pass_url)["kind"],
        "succeeded"
    );
    assert_eq!(fixture.count("rl.example.test", "/handled-429-pass"), 1);

    // 5. Cut 429 fails as `response_truncated` (NOT rate-limit retry) AND retains
    //    its trusted `Retry-After` wait so subsequent work on `cut.example.test`
    //    ends `failed` (`response_unavailable`, `status: null`) unsent.
    let cut_url = fixture.url("cut.example.test", "/cut-429");
    let after_cut_url = fixture.url("cut.example.test", "/after-cut-429");
    let (fin_cut, out_cut) = code_free_run(
        &mut engine,
        "rl-cut-429",
        &[
            json!({ "url": cut_url, "label": "page" }),
            json!({ "url": after_cut_url, "label": "page" }),
        ],
        &base_settings(
            &hosts,
            json!({
                "politeness": {
                    "domain": { "delay": 0, "concurrency": 1 },
                    "backoff": { "initial": 10, "max": 20 },
                    "retry_after": { "max": 1000 },
                    "sharing": "run",
                },
                "crawl": { "retry": { "max": 0, "rate_limit": true } },
            }),
        ),
    );
    assert_eq!(fin_cut["result"]["lifecycle"], "finished", "{fin_cut}");
    let o_cut = outcome_for(&out_cut, &cut_url);
    assert_eq!(o_cut["kind"], "failed", "{o_cut}");
    assert_eq!(o_cut["errors"][0]["code"], "response_truncated", "{o_cut}");
    let o_after_cut = outcome_for(&out_cut, &after_cut_url);
    assert_eq!(o_after_cut["kind"], "failed", "{o_after_cut}");
    assert_eq!(
        o_after_cut["errors"][0]["code"], "response_unavailable",
        "{o_after_cut}"
    );
    assert!(
        o_after_cut["errors"][0]["details"]["status"].is_null(),
        "held unsent request must carry null status: {o_after_cut}"
    );
    assert_eq!(fixture.count("cut.example.test", "/after-cut-429"), 0);

    // 6. Handler-only `blocked(rate_limit)` on a 200 page is NOT retried by `crawl.retry.rate_limit`.
    let handler_only_url = fixture.url("rl.example.test", "/ok-handler-429");
    let started = engine.call(
        "start-handler-only",
        "crawl.start",
        &json!({
            "run_id": "rl-handler-only",
            "seeds": [{ "url": handler_only_url, "label": "page" }],
            "labels": { "page": {} },
            "settings": base_settings(&hosts, json!({})),
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");
    let req = loop {
        let msg = engine.next().expect("expected crawl_request.handle");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": req["id"],
        "error": {
            "code": -32003,
            "message": "blocked",
            "data": {
                "code": "blocked",
                "retryable": true,
                "cause": "rate_limit",
                "url": handler_only_url,
                "status": 429,
            }
        }
    }));
    let fin_ho = engine.call(
        "finish-handler-only",
        "run.finish",
        &json!({ "run_id": "rl-handler-only" }),
        &mut |_| None,
    );
    assert_eq!(fin_ho["result"]["lifecycle"], "finished", "{fin_ho}");
    let out_ho = engine.call(
        "outcomes-handler-only",
        "run.outcomes",
        &json!({ "run_id": "rl-handler-only" }),
        &mut |_| None,
    );
    let ho_list = out_ho["result"]["outcomes"].as_array().unwrap();
    assert_eq!(outcome_for(ho_list, &handler_only_url)["kind"], "blocked");
    assert_eq!(fixture.count("rl.example.test", "/ok-handler-429"), 1);

    let _ = engine.finish();
}

/// With `run_state.batch.sync: "never"`, durable batch proof is unavailable so
/// `crawl.retry.rate_limit` withholds the retry, retains `blocked(rate_limit)`,
/// and records `rate_limit_retry_unproved`; manual `run.retry_failed` with
/// `blocked: true` remains distinct and re-admits the request (#4851).
#[test]
fn rate_limit_retry_withholds_unproved_sync_never_and_keeps_manual_retry_distinct() {
    let fixture = RateLimitFixture::start();
    let hosts = ["unproved.example.test"];
    let env = TestEnv::new();
    let mut engine = attached(&env);

    let url = fixture.url("unproved.example.test", "/once-429-unproved");
    let settings = base_settings(
        &hosts,
        json!({
            "run_state": { "batch": { "sync": "never" } },
            "crawl": { "retry": { "max": 1, "rate_limit": true } },
        }),
    );

    let (finished, outcomes) = code_free_run(
        &mut engine,
        "rl-unproved",
        &[json!({ "url": url, "label": "page" })],
        &settings,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(outcome_for(&outcomes, &url)["kind"], "blocked");
    assert_eq!(outcome_for(&outcomes, &url)["cause"], "rate_limit");
    assert_eq!(
        fixture.count("unproved.example.test", "/once-429-unproved"),
        1,
        "unproved batch sync must withhold retry without sending a second GET"
    );
    let warnings = finished["result"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"].as_str() == Some("rate_limit_retry_unproved")),
        "expected rate_limit_retry_unproved warning: {warnings:?}"
    );

    // Manual `run.retry_failed(blocked: true)` re-admits distinctly and succeeds on hit 2.
    let retried = engine.call(
        "retry-manual",
        "run.retry_failed",
        &json!({ "run_id": "rl-unproved", "blocked": true, "settings": settings }),
        &mut |_| None,
    );
    assert_eq!(retried["result"]["readmitted"], 1, "{retried}");
    let finished2 = engine.call(
        "finish-after-manual",
        "run.finish",
        &json!({ "run_id": "rl-unproved" }),
        &mut |_| None,
    );
    assert_eq!(finished2["result"]["lifecycle"], "finished", "{finished2}");
    let outcomes2 = engine.call(
        "outcomes-after-manual",
        "run.outcomes",
        &json!({ "run_id": "rl-unproved" }),
        &mut |_| None,
    );
    let list2 = outcomes2["result"]["outcomes"].as_array().unwrap();
    assert_eq!(outcome_for(list2, &url)["kind"], "succeeded");
    assert_eq!(
        fixture.count("unproved.example.test", "/once-429-unproved"),
        2
    );

    let _ = engine.finish();
}

/// Verifies Bug 1 (AB-BA cross-domain redirects at concurrency 1 complete with
/// zero deadlock), Bug 2 (redirected answering-domain 429 + `Retry-After` holds
/// `answering.example.test` across sharing Runs without holding `origin.example.test`),
/// 19 redirects default vs 20 `too_many_redirects`, cross-origin `Authorization`
/// stripping, and fresh robots.txt 503 refusal with zero unauthorized requests (#4851).
#[test]
fn rate_limit_retry_cross_domain_abba_answering_domain_and_redirect_invariants() {
    let fixture = RateLimitFixture::start();
    let hosts = [
        "abba-a.test",
        "abba-b.test",
        "origin-site.test",
        "answering-site.test",
        "chain-site.test",
        "auth-a.test",
        "auth-b.test",
        "robots503.test",
    ];
    let env = TestEnv::new();
    // Ensure at least two concurrent HTTP fetches even under host load so the
    // AB-BA redirect barrier can synchronize both hop-0 requests simultaneously.
    env.user_configuration("governor.http.floor = 4\ngovernor.http.ceiling = 4\n");
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env("GF_TEST_RL_TOKEN", "hop-check-secret");
    });

    // 1. Bug 1: AB-BA cross-domain redirects at concurrency 1 with barrier forcing
    //    simultaneous hop-0 flight must release lead permits and finish cleanly.
    let abba_a = fixture.url("abba-a.test", "/abba-a");
    let abba_b = fixture.url("abba-b.test", "/abba-b");
    let (fin_abba, out_abba) = code_free_run(
        &mut engine,
        "rl-abba",
        &[
            json!({ "url": abba_a, "label": "page" }),
            json!({ "url": abba_b, "label": "page" }),
        ],
        &base_settings(
            &hosts,
            json!({
                "politeness": {
                    "domain": { "delay": 0, "concurrency": 1 },
                    "sharing": "shared",
                },
                "crawl": {
                    "handler": { "concurrency": 4 },
                    "scope": { "strategy": "all" },
                    "retry": { "max": 0 },
                },
            }),
        ),
    );
    assert_eq!(fin_abba["result"]["lifecycle"], "finished", "{fin_abba}");
    assert_eq!(outcome_for(&out_abba, &abba_a)["kind"], "succeeded");
    assert_eq!(outcome_for(&out_abba, &abba_b)["kind"], "succeeded");

    // 2. Bug 2: Answering domain across sharing Runs.
    //    `origin-site.test/redir-to-429` redirects to `answering-site.test/long-429` (Retry-After: 3600).
    let redir_url = fixture.url("origin-site.test", "/redir-to-429");
    let origin_ok = fixture.url("origin-site.test", "/origin-ok");
    let answering_held_1 = fixture.url("answering-site.test", "/answering-held-1");
    let shared_settings = base_settings(
        &hosts,
        json!({
            "politeness": {
                "domain": { "delay": 0, "concurrency": 1 },
                "retry_after": { "max": 2000 },
                "sharing": "shared",
            },
            "crawl": {
                "scope": { "strategy": "all" },
                "retry": { "max": 0, "rate_limit": true },
            },
        }),
    );
    let (fin_r1, out_r1) = code_free_run(
        &mut engine,
        "rl-answering-r1",
        &[
            json!({ "url": redir_url, "label": "page" }),
            json!({ "url": origin_ok, "label": "page" }),
        ],
        &shared_settings,
    );
    assert_eq!(fin_r1["result"]["lifecycle"], "finished", "{fin_r1}");
    assert_eq!(outcome_for(&out_r1, &redir_url)["kind"], "blocked");
    assert_eq!(
        outcome_for(&out_r1, &origin_ok)["kind"],
        "succeeded",
        "origin-site.test must NOT be held by answering-site.test's 429"
    );

    // Sharing Run 2 on the same Goodfetch home observes answering-site.test's shared hold
    // and fails unsent with `response_unavailable` and `status: null`.
    let (fin_r2, out_r2) = code_free_run(
        &mut engine,
        "rl-answering-r2",
        &[json!({ "url": answering_held_1, "label": "page" })],
        &shared_settings,
    );
    assert_eq!(fin_r2["result"]["lifecycle"], "finished", "{fin_r2}");
    let o_held = outcome_for(&out_r2, &answering_held_1);
    assert_eq!(o_held["kind"], "failed", "{o_held}");
    assert_eq!(
        o_held["errors"][0]["code"], "response_unavailable",
        "{o_held}"
    );
    assert!(
        o_held["errors"][0]["details"]["status"].is_null(),
        "held unsent request in sharing Run must report null status: {o_held}"
    );
    assert_eq!(
        fixture.count("answering-site.test", "/answering-held-1"),
        0,
        "sharing Run must send zero requests to held answering domain"
    );

    // 3. 19 redirects default succeeds (20 requests), 20 fails with `too_many_redirects`,
    //    and cross-origin redirect strips `Authorization`.
    let chain_19 = fixture.url("chain-site.test", "/chain-ok/19");
    let chain_20 = fixture.url("chain-site.test", "/chain-over/20");
    let auth_start = fixture.url("auth-a.test", "/auth-redirect");
    let (fin_chain, out_chain) = code_free_run(
        &mut engine,
        "rl-redirects",
        &[
            json!({ "url": chain_19, "label": "page" }),
            json!({ "url": chain_20, "label": "page" }),
            json!({
                "url": auth_start,
                "label": "page",
                "secret_headers": {
                    "Authorization": {
                        "form": "value",
                        "placeholder": "api_token",
                        "prefix": "Bearer ",
                    }
                },
            }),
        ],
        &base_settings(
            &hosts,
            json!({
                "crawl": {
                    "scope": { "strategy": "all" },
                    "retry": { "max": 0 },
                },
                "secrets": {
                    "placeholders": {
                        "api_token": {
                            "reference": "env:GF_TEST_RL_TOKEN",
                            "domains": ["auth-a.test"],
                        }
                    }
                },
            }),
        ),
    );
    assert_eq!(fin_chain["result"]["lifecycle"], "finished", "{fin_chain}");
    assert_eq!(outcome_for(&out_chain, &chain_19)["kind"], "succeeded");
    let o_20 = outcome_for(&out_chain, &chain_20);
    assert_eq!(o_20["kind"], "failed", "{o_20}");
    assert_eq!(o_20["errors"][0]["code"], "too_many_redirects", "{o_20}");
    assert_eq!(outcome_for(&out_chain, &auth_start)["kind"], "succeeded");

    let snap = fixture.snapshot();
    assert!(
        snap.iter().any(|r| {
            r.host == "auth-a.test"
                && r.path == "/auth-redirect"
                && r.headers.get("authorization").map(String::as_str)
                    == Some("Bearer hop-check-secret")
        }),
        "first hop must send Authorization"
    );
    assert!(
        snap.iter().any(|r| {
            r.method == "GET"
                && r.host == "auth-b.test"
                && r.path == "/auth-check"
                && !r.headers.contains_key("authorization")
        }),
        "cross-origin redirect must strip Authorization: {snap:?}"
    );

    // 4. Fresh robots.txt returning 503 refuses the target with zero unauthorized requests.
    let robots_page = fixture.url("robots503.test", "/secret-page");
    let (fin_rob, out_rob) = code_free_run(
        &mut engine,
        "rl-robots-503",
        &[json!({ "url": robots_page, "label": "page" })],
        &base_settings(
            &hosts,
            json!({
                "crawl": { "retry": { "max": 0 } },
                "site_preferences": { "respect_robots_txt": true },
            }),
        ),
    );
    assert_eq!(fin_rob["result"]["lifecycle"], "finished", "{fin_rob}");
    let o_rob = outcome_for(&out_rob, &robots_page);
    assert_eq!(o_rob["kind"], "skipped", "{o_rob}");
    assert_eq!(o_rob["reason"], "robots_txt", "{o_rob}");
    assert_eq!(
        fixture.count("robots503.test", "/secret-page"),
        0,
        "fresh robots.txt 503 must dispatch zero unauthorized origin requests"
    );

    let _ = engine.finish();
}
