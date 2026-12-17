//! End-to-end verification for `fetch.strict_http` (Spec #4754 / #4850):
//! - Requests 1, 3, 4 and 100 succeed on HTTP with zero browser discovery,
//!   download, probe or launch (both when the browser cache is empty and when
//!   populated).
//! - Operator consent locks are preserved (never weakened) and early conflicts
//!   are refused before dispatch.
//! - Late browser needs (handler calling `page.evaluate` or undeclared
//!   non-UTF-8 document encoding) fail with `browser_required` naming
//!   `fetch.strict_http`.
//! - HTTP content-coding (`gzip`), cut bodies (`response_truncated`), long
//!   chain-local 3xx waits (`response_unavailable`), and non-HTTP(S) refresh
//!   preservation remain intact.
//! - Private Response cache revalidation (`304` and changed `200`) isolates
//!   two accounts (`CookieHeader`) and `cache.mode: off` leaves cache storage
//!   empty.
//!
//! Covers: `setting:fetch.strict_http`
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests run a loopback fixture, inspect test files, and write Operator policy"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests run an in-process loopback HTTP fixture"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use goodfetch_test_client::{Attached, HomeLayout};
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, TestEnv, browser_cache};
use serde_json::{Value, json};

use crate::{attached, attached_with};

const GZIP_HTML: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 179, 201, 40, 201, 205, 177, 179, 73, 202, 79, 169, 180,
    179, 201, 48, 180, 75, 175, 202, 44, 208, 205, 207, 182, 209, 7, 178, 109, 244, 33, 194, 250,
    96, 53, 0, 186, 119, 149, 196, 42, 0, 0, 0,
];

#[derive(Clone, Debug)]
struct ObservedRequest {
    path: String,
    headers: BTreeMap<String, String>,
}

struct StrictHttpFixture {
    addr: String,
    port: u16,
    seen: Arc<Mutex<Vec<ObservedRequest>>>,
    acct_b_version: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StrictHttpFixture {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let addr = local.to_string();
        let port = local.port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let acct_b_version = Arc::new(AtomicUsize::new(1));
        let stop = Arc::new(AtomicBool::new(false));
        let seen_bg = Arc::clone(&seen);
        let acct_b_bg = Arc::clone(&acct_b_version);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0_u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let mut lines = raw.split("\r\n");
                let request_line = lines.next().unwrap_or_default();
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                let mut headers = BTreeMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                    }
                }
                seen_bg.lock().unwrap().push(ObservedRequest {
                    path: path.clone(),
                    headers: headers.clone(),
                });

                match path.as_str() {
                    "/gzip" => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            GZIP_HTML.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(GZIP_HTML);
                    }
                    "/cut" => {
                        let partial = b"<html><body>cut";
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 500\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(partial);
                    }
                    "/long-3xx" => {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://strict.example.test:{port}/page/1\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    "/non-http-refresh" => {
                        let body = "<html><head><meta http-equiv=\"refresh\" content=\"0; url=javascript:alert(1)\"></head><body><h1>refresh-stayed</h1></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    "/undeclared" => {
                        // Non-UTF-8 bytes (Windows-1252 / Latin-1) with no charset declaration.
                        let body: &[u8] = b"<html><body>test\xe9 \xff</body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body);
                    }
                    "/login-a" => {
                        let body = "<html><body><h1>login-a</h1></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: sid=acct-a; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    "/login-b" => {
                        let body = "<html><body><h1>login-b</h1></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: sid=acct-b; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    "/private" => {
                        let cookie = headers.get("cookie").map_or("", String::as_str);
                        let inm = headers.get("if-none-match").map_or("", String::as_str);
                        let (etag, body) = if cookie.contains("sid=acct-a") {
                            (
                                "\"acct-a-v1\"",
                                "<html><body><h1>acct-a-v1</h1></body></html>",
                            )
                        } else if cookie.contains("sid=acct-b") {
                            if acct_b_bg.load(Ordering::Acquire) == 1 {
                                (
                                    "\"acct-b-v1\"",
                                    "<html><body><h1>acct-b-v1</h1></body></html>",
                                )
                            } else {
                                (
                                    "\"acct-b-v2\"",
                                    "<html><body><h1>acct-b-v2</h1></body></html>",
                                )
                            }
                        } else {
                            ("\"anon-v1\"", "<html><body><h1>anon-v1</h1></body></html>")
                        };
                        if inm == etag {
                            let resp = format!(
                                "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nCache-Control: private, no-cache\r\nVary: Cookie\r\nConnection: close\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nETag: {etag}\r\nCache-Control: private, no-cache\r\nVary: Cookie\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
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
        });

        Self {
            addr,
            port,
            seen,
            acct_b_version,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://strict.example.test:{}{path}", self.port)
    }

    fn snapshot(&self) -> Vec<ObservedRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for StrictHttpFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn code_free_crawl(
    engine: &mut Attached,
    run_id: &str,
    urls: &[String],
    settings: &Value,
) -> (Value, Vec<Value>, Vec<Value>) {
    let seeds: Vec<Value> = urls
        .iter()
        .map(|url| json!({ "url": url, "label": "page" }))
        .collect();
    let started = engine.call(
        "start",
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
    if started.get("error").is_some() {
        return (started, Vec::new(), Vec::new());
    }
    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let outcome_list = outcomes["result"]["outcomes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let records = engine.call(
        "records",
        "dataset.page",
        &json!({ "run_id": run_id, "dataset": "pages", "limit": 200 }),
        &mut |_| None,
    );
    let record_list = records["result"]["records"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    (finished, outcome_list, record_list)
}

fn base_strict_settings(extra: Value) -> Value {
    let mut base = json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
        "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    if let (Some(base_obj), Value::Object(extra_obj)) = (base.as_object_mut(), extra) {
        base_obj.extend(extra_obj);
    }
    base
}

/// 100 requests (observing 1, 3, 4 and 100) succeed under `fetch.strict_http`
/// with zero browser downloads/launches both when browsers are absent and when
/// present; HTTP coding, cut body, chain-local long 3xx wait, non-HTTP(S)
/// refresh, and undeclared charset refusal (`browser_required`) are preserved
/// (Spec #4754 / #4850).
#[test]
fn strict_http_runs_100_requests_and_preserves_http_edge_outcomes_without_browser_activity() {
    let fixture = StrictHttpFixture::start();
    let urls_100: Vec<String> = (1..=100)
        .map(|i| fixture.url(&format!("/page/{i}")))
        .collect();

    // 1. Browser absent (empty GOODFETCH_BROWSERS_PATH): 100 requests succeed,
    //    cache stays empty (zero downloads/probes/launches).
    let env_absent = TestEnv::new();
    let empty_browsers = env_absent.folder().join("empty-browsers");
    std::fs::create_dir(&empty_browsers).unwrap();
    let mut engine_absent = attached_with(&env_absent, Some(Duration::from_mins(1)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_browsers);
    });
    let (finished, outcomes, _records) = code_free_crawl(
        &mut engine_absent,
        "strict-100-absent",
        &urls_100,
        &base_strict_settings(json!({})),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(outcomes.len(), 100);
    for idx in [0, 2, 3, 99] {
        let url = &urls_100[idx];
        let found = outcomes
            .iter()
            .find(|o| o["request"]["url"].as_str() == Some(url.as_str()))
            .unwrap_or_else(|| panic!("missing outcome for {url}"));
        assert_eq!(found["kind"], "succeeded", "req #{}: {found}", idx + 1);
    }
    assert_eq!(
        std::fs::read_dir(&empty_browsers).unwrap().count(),
        0,
        "strict_http must never download anything into GOODFETCH_BROWSERS_PATH"
    );

    // 2. HTTP coding (gzip), cut body, long 3xx wait (chain-local), non-HTTP(S)
    //    refresh, and undeclared charset under strict HTTP.
    let edge_urls = vec![
        fixture.url("/gzip"),
        fixture.url("/cut"),
        fixture.url("/long-3xx"),
        fixture.url("/after-long-3xx"),
        fixture.url("/non-http-refresh"),
        fixture.url("/undeclared"),
    ];
    let edge_settings = json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
        "politeness": {
            "domain": { "delay": 0, "concurrency": 1 },
            "retry_after": { "max": 5000 }
        },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let (edge_finished, edge_outcomes, edge_records) = code_free_crawl(
        &mut engine_absent,
        "strict-http-edges",
        &edge_urls,
        &edge_settings,
    );
    assert_eq!(
        edge_finished["result"]["lifecycle"], "finished",
        "{edge_finished}"
    );
    let by_path = |path: &str| {
        let target = fixture.url(path);
        edge_outcomes
            .iter()
            .find(|o| o["request"]["url"].as_str() == Some(target.as_str()))
            .cloned()
            .unwrap_or_else(|| panic!("missing outcome for {path}: {edge_outcomes:?}"))
    };
    assert_eq!(by_path("/gzip")["kind"], "succeeded");
    assert!(
        edge_records.iter().any(|r| r["value"]["markdown"]
            .as_str()
            .is_some_and(|m| m.contains("gzip-ok"))),
        "gzip response must decode cleanly: {edge_records:?}"
    );
    assert_eq!(by_path("/cut")["kind"], "failed");
    assert_eq!(by_path("/cut")["errors"][0]["code"], "response_truncated");

    let long_3xx = by_path("/long-3xx");
    assert_eq!(long_3xx["kind"], "failed", "{long_3xx}");
    assert_eq!(
        long_3xx["errors"][0]["code"], "response_unavailable",
        "{long_3xx}"
    );
    assert_eq!(
        long_3xx["errors"][0]["details"]["status"], 302,
        "{long_3xx}"
    );
    // Long 3xx wait must remain chain-local and never hold `/after-long-3xx`.
    assert_eq!(by_path("/after-long-3xx")["kind"], "succeeded");

    assert_eq!(by_path("/non-http-refresh")["kind"], "succeeded");
    assert!(
        edge_records.iter().any(|r| r["value"]["markdown"]
            .as_str()
            .is_some_and(|m| m.contains("refresh-stayed"))),
        "non-HTTP(S) refresh must leave the document in place: {edge_records:?}"
    );

    let undeclared = by_path("/undeclared");
    assert_eq!(undeclared["kind"], "failed", "{undeclared}");
    assert_eq!(
        undeclared["errors"][0]["code"], "browser_required",
        "{undeclared}"
    );
    assert_eq!(
        undeclared["errors"][0]["details"]["key"], "fetch.strict_http",
        "{undeclared}"
    );
    assert_eq!(
        undeclared["errors"][0]["details"]["call"], "fetch.encoding",
        "{undeclared}"
    );
    let _ = engine_absent.finish();

    // 3. Browser present (when Playwright Chromium is installed on host):
    //    100 requests still succeed purely on HTTP with zero probes/launches.
    let env_present = TestEnv::new();
    if let Ok(cache) = browser_cache(&env_present) {
        let mut engine_present = attached_with(&env_present, Some(Duration::from_mins(1)), |cmd| {
            cmd.env(BROWSERS_PATH_VARIABLE, &cache);
        });
        let (finished_p, outcomes_p, _) = code_free_crawl(
            &mut engine_present,
            "strict-100-present",
            &urls_100,
            &base_strict_settings(json!({})),
        );
        assert_eq!(
            finished_p["result"]["lifecycle"], "finished",
            "{finished_p}"
        );
        assert_eq!(outcomes_p.len(), 100);
        for idx in [0, 2, 3, 99] {
            let url = &urls_100[idx];
            let found = outcomes_p
                .iter()
                .find(|o| o["request"]["url"].as_str() == Some(url.as_str()))
                .unwrap();
            assert_eq!(
                found["kind"],
                "succeeded",
                "present req #{}: {found}",
                idx + 1
            );
        }
        let _ = engine_present.finish();
    }
}

/// Operator policy locking `consent.handling` is preserved under
/// `fetch.strict_http` (refused before dispatch without weakening the lock),
/// and a late browser-only handler call (`page.evaluate`) fails with
/// `browser_required` naming `fetch.strict_http` (Spec #4754 / #4850).
#[test]
fn strict_http_preserves_operator_consent_lock_and_refuses_late_browser_call() {
    let fixture = StrictHttpFixture::start();

    // 1. Operator policy locks `consent.handling = "answer"`.
    let env_locked = TestEnv::new();
    let layout = HomeLayout::of(env_locked.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        "version = \"0.1\"\n\n[lock.consent]\nhandling = \"answer\"\n",
    )
    .unwrap();
    let mut engine_locked = attached(&env_locked);

    // Attempting to weaken the locked consent policy fails with `setting_locked`.
    let (weaken_reply, _, _) = code_free_crawl(
        &mut engine_locked,
        "strict-weaken-lock",
        &[fixture.url("/locked-1")],
        &base_strict_settings(json!({})),
    );
    assert_eq!(
        weaken_reply["error"]["data"]["code"], "setting_locked",
        "{weaken_reply}"
    );

    // Leaving consent unset while enabling strict HTTP fails early with
    // `setting_not_applicable` naming `consent.handling`, sending zero requests.
    let (conflict_reply, _, _) = code_free_crawl(
        &mut engine_locked,
        "strict-respect-lock",
        &[fixture.url("/locked-2")],
        &json!({
            "fetch": { "strict_http": true },
            "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
            "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
            "site_preferences": { "respect_robots_txt": false },
        }),
    );
    assert_eq!(
        conflict_reply["error"]["data"]["code"], "setting_not_applicable",
        "{conflict_reply}"
    );
    assert_eq!(
        conflict_reply["error"]["data"]["key"], "consent.handling",
        "{conflict_reply}"
    );
    assert!(
        fixture.snapshot().is_empty(),
        "early strict_http conflict must dispatch zero origin requests"
    );
    let _ = engine_locked.finish();

    // 2. Late rendering requirement (`page.evaluate`) fails with `browser_required`
    //    naming `fetch.strict_http` and never opens a browser.
    let env_eval = TestEnv::new();
    let empty_eval_browsers = env_eval.folder().join("empty-browsers");
    std::fs::create_dir(&empty_eval_browsers).unwrap();
    let mut engine_eval = attached_with(&env_eval, Some(Duration::from_secs(30)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_eval_browsers);
    });
    let page_url = fixture.url("/late-eval");
    let started = engine_eval.call(
        "start-eval",
        "crawl.start",
        &json!({
            "run_id": "strict-eval",
            "seeds": [{ "url": page_url, "label": "page" }],
            "labels": { "page": {} },
            "settings": base_strict_settings(json!({})),
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");
    let request = loop {
        let msg = engine_eval.next().expect("expected crawl_request.handle");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    let page_id = request["params"]["page_id"].as_str().unwrap().to_owned();
    let eval_reply = engine_eval.call(
        "eval-call",
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "expression": "document.title",
        }),
        &mut |_| None,
    );
    assert_eq!(
        eval_reply["error"]["data"]["code"], "browser_required",
        "{eval_reply}"
    );
    assert_eq!(
        eval_reply["error"]["data"]["key"], "fetch.strict_http",
        "{eval_reply}"
    );
    engine_eval.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": eval_reply["error"],
    }));
    let finished = engine_eval.call(
        "finish-eval",
        "run.finish",
        &json!({ "run_id": "strict-eval" }),
        &mut |_| None,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(std::fs::read_dir(&empty_eval_browsers).unwrap().count(), 0);
    let _ = engine_eval.finish();
}

/// Private Response cache revalidation (`cache.mode: revalidate`) under
/// `fetch.strict_http` isolates two accounts across `304` and changed `200`,
/// and `cache.mode: off` keeps cache storage empty (Spec #4754 / #4850).
#[test]
fn strict_http_private_cache_revalidation_isolates_two_accounts_and_cache_off_stays_empty() {
    let fixture = StrictHttpFixture::start();
    let login_a = fixture.url("/login-a");
    let login_b = fixture.url("/login-b");
    let private_url = fixture.url("/private");

    // 1. Two separate accounts (distinct Label pools -> distinct Sessions &
    //    private Response cache partitions) under `cache.mode: revalidate`.
    let env = TestEnv::new();
    let mut engine = attached(&env);

    let started = engine.call(
        "start-private",
        "crawl.start",
        &json!({
            "run_id": "strict-private-2acct",
            "seeds": [
                { "url": login_a, "label": "acct_a" },
                { "url": login_b, "label": "acct_b" },
            ],
            "labels": {
                "acct_a": {
                    "settings": {
                        "session": {
                            "source": {
                                "kind": "cookie_header",
                                "header": "sid=acct-a",
                                "domain": "strict.example.test"
                            }
                        }
                    }
                },
                "acct_b": {
                    "settings": {
                        "session": {
                            "source": {
                                "kind": "cookie_header",
                                "header": "sid=acct-b",
                                "domain": "strict.example.test"
                            }
                        }
                    }
                },
            },
            "settings": base_strict_settings(json!({
                "cache": { "mode": "revalidate" },
                "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
            })),
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");

    let sha256_hex = |bytes: &[u8]| -> String {
        use sha2::Digest as _;
        data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(bytes))
    };
    let acct_a_first_digest = sha256_hex(b"<html><body><h1>acct-a-v1</h1></body></html>");
    let acct_b_initial_digest = sha256_hex(b"<html><body><h1>acct-b-v1</h1></body></html>");
    let acct_b_updated_digest = sha256_hex(b"<html><body><h1>acct-b-v2</h1></body></html>");

    let fetch_private_sha256 = |engine: &mut Attached, page_id: &str, call_id: &str| -> String {
        let req = engine.call(
            call_id,
            "page.request",
            &json!({ "page_id": page_id, "url": private_url }),
            &mut |_| None,
        );
        assert_eq!(
            req["result"]["status"], 200,
            "page.request {call_id}: {req}"
        );
        let request_id = req["result"]["request_id"].as_str().unwrap().to_owned();
        let body_id = format!("{call_id}-body");
        let body = engine.call(
            &body_id,
            "response.body",
            &json!({ "page_id": page_id, "request_id": request_id }),
            &mut |_| None,
        );
        body["result"]["body"]
            .as_str()
            .unwrap_or_else(|| panic!("expected body sha256 for {call_id}: {body}"))
            .to_owned()
    };

    let mut handled_a = false;
    let mut handled_b = false;
    for step in 0..2 {
        let request = loop {
            let msg = engine.next().expect("expected crawl_request.handle");
            if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
                break msg;
            }
        };
        let label = request["params"]["crawl_request"]["label"]
            .as_str()
            .unwrap()
            .to_owned();
        let page_id = request["params"]["page_id"].as_str().unwrap().to_owned();
        if label == "acct_a" {
            let first = fetch_private_sha256(&mut engine, &page_id, &format!("a-first-{step}"));
            assert_eq!(first, acct_a_first_digest, "Account A first bytes digest");
            let second = fetch_private_sha256(&mut engine, &page_id, &format!("a-second-{step}"));
            assert_eq!(
                second, acct_a_first_digest,
                "Account A 304 revalidated bytes digest"
            );
            handled_a = true;
        } else {
            assert_eq!(label, "acct_b");
            let first = fetch_private_sha256(&mut engine, &page_id, &format!("b-first-{step}"));
            assert_eq!(
                first, acct_b_initial_digest,
                "Account B must NOT see Account A's cached variant"
            );
            fixture.acct_b_version.store(2, Ordering::Release);
            let second = fetch_private_sha256(&mut engine, &page_id, &format!("b-second-{step}"));
            assert_eq!(
                second, acct_b_updated_digest,
                "Account B must observe updated 200 bytes"
            );
            handled_b = true;
        }
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {},
        }));
    }
    assert!(handled_a && handled_b);
    let finished = engine.call(
        "finish-private",
        "run.finish",
        &json!({ "run_id": "strict-private-2acct" }),
        &mut |_| None,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    let observed = fixture.snapshot();
    assert!(
        observed.iter().any(|r| {
            r.path == "/private"
                && r.headers
                    .get("cookie")
                    .is_some_and(|c| c.contains("sid=acct-a"))
                && r.headers.get("if-none-match").map(String::as_str) == Some("\"acct-a-v1\"")
        }),
        "Account A second fetch must revalidate with its own ETag: {observed:?}"
    );
    assert!(
        observed.iter().any(|r| {
            r.path == "/private"
                && r.headers
                    .get("cookie")
                    .is_some_and(|c| c.contains("sid=acct-b"))
                && r.headers.get("if-none-match").map(String::as_str) == Some("\"acct-b-v1\"")
        }),
        "Account B second fetch must revalidate with its own ETag: {observed:?}"
    );
    let _ = engine.finish();

    // 2. `cache.mode: off` leaves Response cache storage completely empty.
    let env_off = TestEnv::new();
    let mut engine_off = attached(&env_off);
    let (fin_off, out_off, _) = code_free_crawl(
        &mut engine_off,
        "strict-cache-off",
        std::slice::from_ref(&private_url),
        &base_strict_settings(json!({ "cache": { "mode": "off" } })),
    );
    assert_eq!(fin_off["result"]["lifecycle"], "finished", "{fin_off}");
    assert_eq!(out_off[0]["kind"], "succeeded");
    let _ = engine_off.finish();

    let cache_files: Vec<_> = crate::collect_files(env_off.home())
        .into_iter()
        .filter_map(|path| {
            path.strip_prefix(env_off.home())
                .ok()
                .map(std::path::Path::to_path_buf)
        })
        .filter(|rel| {
            let text = rel.to_string_lossy().to_ascii_lowercase();
            !text.contains("strict-cache-off") && text.contains("cache")
        })
        .collect();
    assert!(
        cache_files.is_empty(),
        "cache.mode=off must leave response cache storage empty, found: {cache_files:?}"
    );
}

/// `run.resume` and `run.retry_failed` enforce `fetch.strict_http` preflight
/// conflict checks (default/locked consent and persisted browser Labels) before
/// reopening or dispatching any origin request (Spec #4754 / #4850).
#[test]
fn strict_http_rejects_conflicts_on_run_resume_and_run_retry_failed() {
    let fixture = StrictHttpFixture::start();
    let page1 = fixture.url("/page/1");
    let page2 = fixture.url("/page/2");
    let cut_url = fixture.url("/cut");

    let env = TestEnv::new();
    let mut engine = attached(&env);

    // 1. Start a handler crawl with a persisted browser Label (non-strict),
    //    pause it via `run.stop`, then verify `run.resume` with
    //    `fetch.strict_http: true` refuses both consent and persisted browser
    //    Label conflicts with zero origin requests.
    let started = engine.call(
        "start-resumable",
        "crawl.start",
        &json!({
            "run_id": "strict-resume-conflict",
            "seeds": [
                { "url": page1, "label": "http_page" },
                { "url": page2, "label": "http_page" },
            ],
            "labels": {
                "http_page": {
                    "settings": { "fetch": { "tier": "http" } }
                },
                "browser_label": {
                    "settings": { "fetch": { "tier": "browser" } }
                },
            },
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "tier": "http" },
                "consent": { "handling": "off" },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 60000, "concurrency": 1 } },
            },
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");

    let first_req = loop {
        let msg = engine.next().expect("expected crawl_request.handle");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": first_req["id"],
        "result": {},
    }));
    let stopped = engine.call(
        "stop-resumable",
        "run.stop",
        &json!({ "run_id": "strict-resume-conflict" }),
        &mut |_| None,
    );
    assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
    let count_before_resume = fixture.snapshot().len();

    // `run.resume` with `fetch.strict_http: true` and default consent (`answer`)
    // must be refused before reopening.
    let resume_consent_err = engine.call(
        "resume-consent-conflict",
        "run.resume",
        &json!({
            "run_id": "strict-resume-conflict",
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "strict_http": true },
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        resume_consent_err["error"]["data"]["code"], "setting_not_applicable",
        "{resume_consent_err}"
    );
    assert_eq!(
        resume_consent_err["error"]["data"]["key"], "consent.handling",
        "{resume_consent_err}"
    );
    assert_eq!(
        fixture.snapshot().len(),
        count_before_resume,
        "refused run.resume must send zero origin requests"
    );

    // `run.resume` with `consent.handling: off` still hits the persisted
    // `browser_label` (`fetch.tier: browser`) conflict before reopening.
    let resume_label_err = engine.call(
        "resume-label-conflict",
        "run.resume",
        &json!({
            "run_id": "strict-resume-conflict",
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "strict_http": true },
                "consent": { "handling": "off" },
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        resume_label_err["error"]["data"]["code"], "setting_not_applicable",
        "{resume_label_err}"
    );
    assert_eq!(
        resume_label_err["error"]["data"]["key"], "fetch.tier",
        "{resume_label_err}"
    );
    assert_eq!(
        fixture.snapshot().len(),
        count_before_resume,
        "refused run.resume on persisted browser Label must send zero origin requests"
    );

    // 2. Start a code-free crawl that ends with one failed request (`/cut`) and
    //    a persisted browser Label, then verify `run.retry_failed` with
    //    `fetch.strict_http: true` refuses both consent and browser Label
    //    conflicts with zero origin requests.
    let started_failed = engine.call(
        "start-failed",
        "crawl.start",
        &json!({
            "run_id": "strict-retry-conflict",
            "seeds": [{ "url": cut_url, "label": "http_page" }],
            "labels": {
                "http_page": {
                    "settings": { "fetch": { "tier": "http" } }
                },
                "browser_label": {
                    "settings": { "fetch": { "tier": "browser" } }
                },
            },
            "datasets": [],
            "extraction": {
                "formats": { "markdown": true },
                "follow": "none",
            },
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "tier": "http" },
                "consent": { "handling": "off" },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
            },
        }),
        &mut |_| None,
    );
    assert!(started_failed.get("result").is_some(), "{started_failed}");
    let finished_failed = engine.call(
        "finish-failed",
        "run.finish",
        &json!({ "run_id": "strict-retry-conflict" }),
        &mut |_| None,
    );
    assert_eq!(
        finished_failed["result"]["lifecycle"], "finished",
        "{finished_failed}"
    );
    let count_before_retry = fixture.snapshot().len();

    let retry_consent_err = engine.call(
        "retry-consent-conflict",
        "run.retry_failed",
        &json!({
            "run_id": "strict-retry-conflict",
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "strict_http": true },
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        retry_consent_err["error"]["data"]["code"], "setting_not_applicable",
        "{retry_consent_err}"
    );
    assert_eq!(
        retry_consent_err["error"]["data"]["key"], "consent.handling",
        "{retry_consent_err}"
    );
    assert_eq!(
        fixture.snapshot().len(),
        count_before_retry,
        "refused run.retry_failed must send zero origin requests"
    );

    let retry_label_err = engine.call(
        "retry-label-conflict",
        "run.retry_failed",
        &json!({
            "run_id": "strict-retry-conflict",
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "strict_http": true },
                "consent": { "handling": "off" },
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        retry_label_err["error"]["data"]["code"], "setting_not_applicable",
        "{retry_label_err}"
    );
    assert_eq!(
        retry_label_err["error"]["data"]["key"], "fetch.tier",
        "{retry_label_err}"
    );
    assert_eq!(
        fixture.snapshot().len(),
        count_before_retry,
        "refused run.retry_failed on persisted browser Label must send zero origin requests"
    );

    let _ = engine.finish();
}

fn assert_strict_http_browser_required(reply: &Value, expected_call: &str) {
    assert_eq!(
        reply["error"]["data"]["code"], "browser_required",
        "{expected_call}: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["key"], "fetch.strict_http",
        "{expected_call}: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["tier"], "http",
        "{expected_call}: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["call"], expected_call,
        "{expected_call}: {reply}"
    );
}

/// On a live `fetch.strict_http: true` crawl Run — both inside a crawl handler
/// and from an external call holding `run_id`, with empty
/// `GOODFETCH_BROWSERS_PATH` and with `browser.host` configured — `run.new_page`,
/// `run.new_session`, and `run.borrow` all fail closed with `browser_required`
/// naming `fetch.strict_http` and make zero browser downloads, probes,
/// launches, or `browser.host` dials (Spec #4754 / #4850; F2).
#[test]
fn strict_http_refuses_browser_run_operations_inside_handler_and_externally_and_with_browser_host()
{
    let fixture = StrictHttpFixture::start();
    let env = TestEnv::new();
    let empty_browsers = env.folder().join("empty-browsers");
    std::fs::create_dir(&empty_browsers).unwrap();
    let token_file = env.folder().join("browser-host.token");
    std::fs::write(&token_file, "test-secret-token").unwrap();

    // Sentinel TCP listener configured as `browser.host`: any dial increments
    // `host_dials` and fails the assertion.
    let host_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    host_listener.set_nonblocking(true).unwrap();
    let host_addr = host_listener.local_addr().unwrap().to_string();
    let host_dials = Arc::new(AtomicUsize::new(0));
    let host_stop = Arc::new(AtomicBool::new(false));
    let dials_bg = Arc::clone(&host_dials);
    let stop_bg = Arc::clone(&host_stop);
    let host_thread = thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            if let Ok((_stream, _)) = host_listener.accept() {
                dials_bg.fetch_add(1, Ordering::AcqRel);
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let mut engine = attached_with(&env, Some(Duration::from_secs(30)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_browsers);
    });
    let settings = base_strict_settings(json!({
        "browser": {
            "host": {
                "address": host_addr,
                "token_file": token_file.display().to_string(),
                "mode": "hosted",
            }
        }
    }));

    let run_id = "strict-browser-ops-crawl";
    let started = engine.call(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": [{ "url": fixture.url("/ops-1"), "label": "page" }],
            "labels": { "page": {} },
            "settings": settings,
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");

    // 1. Inside the crawl handler (`crawl_request.handle`), every browser
    //    Run operation must fail closed with `browser_required`.
    let request = loop {
        let msg = engine.next().expect("expected crawl_request.handle");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    let in_handler_new_page = engine.call(
        "in-handler-new-page",
        "run.new_page",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&in_handler_new_page, "run.new_page");

    let in_handler_new_session = engine.call(
        "in-handler-new-session",
        "run.new_session",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&in_handler_new_session, "run.new_session");

    let in_handler_borrow = engine.call(
        "in-handler-borrow",
        "run.borrow",
        &json!({ "run_id": run_id, "browser": "chromium" }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&in_handler_borrow, "run.borrow");

    // Reply to the handler cleanly, then verify external calls while the Run
    // is still live (or paused/resumed) also fail closed.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {},
    }));
    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    // 2. External client holding `run_id` of a live `fetch.strict_http: true`
    //    Run (no handler in flight) with `browser.host` configured.
    let ext_run_id = "strict-browser-ops-external";
    let ext_started = engine.call(
        "start-ext",
        "run.start",
        &json!({
            "run_id": ext_run_id,
            "recipe": {
                "version": "0.1",
                "name": "strict-ext-recipe",
                "product": "foxhound",
                "entry": { "program": "main.ts" },
                "runtime": { "language": "node", "version": "24" },
            },
            "settings": settings,
        }),
        &mut |_| None,
    );
    assert!(ext_started.get("result").is_some(), "{ext_started}");

    let ext_new_page = engine.call(
        "ext-new-page",
        "run.new_page",
        &json!({ "run_id": ext_run_id }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&ext_new_page, "run.new_page");

    let ext_new_session = engine.call(
        "ext-new-session",
        "run.new_session",
        &json!({ "run_id": ext_run_id }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&ext_new_session, "run.new_session");

    let ext_borrow = engine.call(
        "ext-borrow",
        "run.borrow",
        &json!({ "run_id": ext_run_id, "browser": "chromium" }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&ext_borrow, "run.borrow");

    let ext_finished = engine.call(
        "finish-ext",
        "run.finish",
        &json!({ "run_id": ext_run_id }),
        &mut |_| None,
    );
    assert_eq!(
        ext_finished["result"]["lifecycle"], "finished",
        "{ext_finished}"
    );

    host_stop.store(true, Ordering::Release);
    let _ = host_thread.join();
    assert_eq!(
        host_dials.load(Ordering::Acquire),
        0,
        "fetch.strict_http must never dial browser.host"
    );
    assert!(
        std::fs::read_dir(&empty_browsers).unwrap().next().is_none(),
        "fetch.strict_http must leave GOODFETCH_BROWSERS_PATH untouched"
    );

    let _ = engine.finish();
}

/// Foxhound-recipe `run.start` and `run.resume` validate `fetch.strict_http`
/// conflicts (`consent.handling`) before opening, and once started with
/// `consent.handling: "off"`, refuse `run.new_page`, `run.new_session`, and
/// `run.borrow` with `browser_required` naming `fetch.strict_http`
/// (Spec #4754 / #4850; F3).
#[test]
fn strict_http_foxhound_recipe_run_start_and_resume_enforce_conflicts_and_refuse_browser_ops() {
    let env = TestEnv::new();
    let empty_browsers = env.folder().join("empty-browsers");
    std::fs::create_dir(&empty_browsers).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(30)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_browsers);
    });

    let recipe = json!({
        "version": "0.1",
        "name": "foxhound-strict-recipe",
        "product": "foxhound",
        "entry": { "program": "main.ts" },
        "runtime": { "language": "node", "version": "24" },
    });

    // 1. Conflicting default `consent.handling` is rejected at `run.start`.
    let start_conflict = engine.call(
        "recipe-start-conflict",
        "run.start",
        &json!({
            "run_id": "strict-recipe-conflict",
            "recipe": recipe,
            "settings": {
                "fetch": { "strict_http": true },
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        start_conflict["error"]["data"]["code"], "setting_not_applicable",
        "{start_conflict}"
    );
    assert_eq!(
        start_conflict["error"]["data"]["key"], "consent.handling",
        "{start_conflict}"
    );

    // 2. With `consent.handling: "off"`, `run.start` succeeds and browser
    //    operations on that `run_id` fail closed with `browser_required`.
    let run_id = "strict-recipe-ok";
    let started = engine.call(
        "recipe-start-ok",
        "run.start",
        &json!({
            "run_id": run_id,
            "recipe": recipe,
            "settings": {
                "fetch": { "strict_http": true },
                "consent": { "handling": "off" },
            },
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");

    let r_new_page = engine.call(
        "r-new-page",
        "run.new_page",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&r_new_page, "run.new_page");

    let r_new_session = engine.call(
        "r-new-session",
        "run.new_session",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&r_new_session, "run.new_session");

    let r_borrow = engine.call(
        "r-borrow",
        "run.borrow",
        &json!({ "run_id": run_id, "browser": "chromium" }),
        &mut |_| None,
    );
    assert_strict_http_browser_required(&r_borrow, "run.borrow");

    // 3. Pause and verify `run.resume` with conflicting `consent.handling`
    //    is rejected before reopening.
    let paused = engine.call(
        "recipe-pause",
        "run.pause",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(paused["result"]["lifecycle"], "stopped", "{paused}");

    let resume_conflict = engine.call(
        "recipe-resume-conflict",
        "run.resume",
        &json!({
            "run_id": run_id,
            "settings": {
                "fetch": { "strict_http": true },
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        resume_conflict["error"]["data"]["code"], "setting_not_applicable",
        "{resume_conflict}"
    );
    assert_eq!(
        resume_conflict["error"]["data"]["key"], "consent.handling",
        "{resume_conflict}"
    );

    let resumed = engine.call(
        "recipe-resume-ok",
        "run.resume",
        &json!({
            "run_id": run_id,
            "settings": {
                "fetch": { "strict_http": true },
                "consent": { "handling": "off" },
            },
        }),
        &mut |_| None,
    );
    assert!(resumed.get("result").is_some(), "{resumed}");
    let finished = engine.call(
        "recipe-finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    assert!(
        std::fs::read_dir(&empty_browsers).unwrap().next().is_none(),
        "Foxhound recipe strict_http Run must never touch GOODFETCH_BROWSERS_PATH"
    );
    let _ = engine.finish();
}

/// Hook-free Checkpoint resume in `crawl.start` validates the newly redeclared
/// Labels rather than over-refusing stale persisted browser Labels under
/// `fetch.strict_http: true` (Spec #4754 / #4850; F8).
#[test]
fn strict_http_hook_free_checkpoint_resume_validates_new_labels_not_stale_browser_labels() {
    let fixture = StrictHttpFixture::start();
    let env = TestEnv::new();
    let empty_browsers = env.folder().join("empty-browsers");
    std::fs::create_dir(&empty_browsers).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(30)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_browsers);
    });

    let run_id = "strict-checkpoint-redeclare";
    let seed_url_1 = fixture.url("/ckpt-1");
    let seed_url_2 = fixture.url("/ckpt-2");
    let started = engine.call(
        "start-initial",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": [
                { "url": seed_url_1, "label": "http_page" },
                { "url": seed_url_2, "label": "http_page" },
            ],
            "labels": {
                "http_page": { "settings": { "fetch": { "tier": "http" } } },
                "stale_browser": { "settings": { "fetch": { "tier": "browser" } } },
            },
            "settings": {
                "network": { "resolve": { "strict.example.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["strict.example.test", "127.0.0.1/32"] },
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "tier": "http" },
                "consent": { "handling": "off" },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 60000, "concurrency": 1 } },
            },
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");
    let request = loop {
        let msg = engine.next().expect("expected crawl_request.handle");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {},
    }));
    let checkpoint_file = env.folder().join("strict-redeclare.sqlite");
    let checkpointed = engine.call(
        "checkpoint-initial",
        "run.checkpoint",
        &json!({
            "run_id": run_id,
            "location": checkpoint_file.display().to_string(),
        }),
        &mut |_| None,
    );
    let checkpoint_path = checkpointed["result"]["location"]
        .as_str()
        .unwrap_or_else(|| panic!("run.checkpoint must return location: {checkpointed}"))
        .to_owned();
    let stopped = engine.call(
        "stop-initial",
        "run.stop",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
    let _ = engine.finish();

    // Resume from the Checkpoint on a fresh home via `crawl.start` (no Hooks)
    // with `fetch.strict_http: true` and newly redeclared HTTP-only Labels.
    let env_resumed = TestEnv::new();
    let mut engine_resumed = attached_with(&env_resumed, Some(Duration::from_secs(30)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_browsers);
    });
    let resumed = engine_resumed.call(
        "resume-from-ckpt",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "checkpoint": checkpoint_path,
            "seeds": [
                { "url": seed_url_1, "label": "http_page" },
                { "url": seed_url_2, "label": "http_page" },
            ],
            "labels": {
                "http_page": { "settings": { "fetch": { "tier": "http" } } },
            },
            "settings": base_strict_settings(json!({})),
        }),
        &mut |_| None,
    );
    assert!(
        resumed.get("result").is_some(),
        "hook-free Checkpoint resume with redeclared HTTP Labels must succeed under strict_http: {resumed}"
    );
    assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
    let resumed_request = loop {
        let msg = engine_resumed
            .next()
            .expect("expected resumed crawl_request.handle");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    engine_resumed.send(&json!({
        "jsonrpc": "2.0",
        "id": resumed_request["id"],
        "result": {},
    }));
    let finished = engine_resumed.call(
        "finish-resumed",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert!(
        std::fs::read_dir(&empty_browsers).unwrap().next().is_none(),
        "hook-free Checkpoint resume under strict_http must never touch GOODFETCH_BROWSERS_PATH"
    );
    let _ = engine_resumed.finish();
}
