//! Canary search on real Run-end Notification deliveries (ADRs 0027 and 0067;
//! spec #608, issues 1385 and 3955): plants a canary Session cookie, a canary
//! Record in a Dataset, canary page text, and the webhook signing secret in a
//! real Foxhound crawl, stops the Run so its configured `webhook` channel
//! delivers an attention Notification, and proves none of those canaries appear
//! in any delivered header or body.
#![expect(
    clippy::disallowed_types,
    reason = "local HTTP site and webhook stand-in receivers outside the engine (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test spawning local TCP stand-ins outside the engine"
)]

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use data_encoding::BASE64;
use goodfetch_test_support::{Canaries, Output, SecretKind, TestEnv};
use serde_json::{Value, json};

use crate::attached_with;

/// Local TCP webhook receiver that captures the raw HTTP request bytes
/// (request line, all headers, and full body) for canary scanning.
struct WebhookStandIn {
    port: u16,
    deliveries: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl WebhookStandIn {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&deliveries);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let raw = read_http_request(&mut stream);
                if !raw.is_empty() {
                    capture.lock().unwrap().push(raw);
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
                let _ = stream.flush();
            }
        });
        Self {
            port,
            deliveries,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/run-end", self.port)
    }
}

impl Drop for WebhookStandIn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    let mut data = Vec::new();
    let mut buf = [0_u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;
    while let Ok(n) = stream.read(&mut buf) {
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if header_end.is_none()
            && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let headers = String::from_utf8_lossy(&data[..pos]);
            for line in headers.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && data.len() >= end + content_length
        {
            break;
        }
    }
    data
}

/// Minimal local HTTP site serving:
/// - `/robots.txt` allowing all paths
/// - `/login` setting `Set-Cookie: sid=<cookie_canary>; Path=/` and returning
///   HTML carrying `<page_canary>`
/// - `/next` recording the incoming `Cookie` header (proving the Run's Session
///   held the canary cookie) and returning HTML carrying `<page_canary>`
struct CanarySite {
    port: u16,
    seen_cookies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CanarySite {
    fn start(cookie_canary: String, page_canary: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_cookies = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen_cookies);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let mut buf = [0_u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/next" {
                    for line in req.lines() {
                        if let Some((name, value)) = line.split_once(':')
                            && name.trim().eq_ignore_ascii_case("cookie")
                        {
                            captured.lock().unwrap().push(value.trim().to_owned());
                        }
                    }
                }
                let (content_type, extra_headers, body) = match path {
                    "/robots.txt" => (
                        "text/plain; charset=utf-8",
                        String::new(),
                        "User-agent: *\nAllow: /\n".to_owned(),
                    ),
                    "/login" => (
                        "text/html; charset=utf-8",
                        format!("Set-Cookie: sid={cookie_canary}; Path=/\r\n"),
                        format!(
                            "<!doctype html><html><head><title>Canary</title></head><body><p>{page_canary}</p></body></html>"
                        ),
                    ),
                    "/next" => (
                        "text/html; charset=utf-8",
                        String::new(),
                        format!(
                            "<!doctype html><html><body><p>Follow-up {page_canary}</p></body></html>"
                        ),
                    ),
                    _ => (
                        "text/plain; charset=utf-8",
                        String::new(),
                        "not found".to_owned(),
                    ),
                };
                let status = if matches!(path, "/robots.txt" | "/login" | "/next") {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            port,
            seen_cookies,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://canary.test:{}{path}", self.port)
    }
}

impl Drop for CanarySite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn drive_canary_crawl(
    engine: &mut goodfetch_test_client::Attached,
    site: &CanarySite,
    record_canary: &str,
    page_canary: &str,
) -> bool {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "canary-notif-run",
            "seeds": [
                { "url": site.url("/login"), "label": "page" },
                { "url": site.url("/next"), "label": "page" },
                { "url": site.url("/pending"), "label": "page" }
            ],
            "datasets": [{ "name": "items" }],
            "labels": { "page": {} },
            "settings": {
                "fetch": { "tier": "http" },
                "consent": { "handling": "off" },
                "network": { "resolve": { "canary.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["127.0.0.1/32"] },
                "politeness": { "domain": { "delay": 0 } },
                "session": { "pool": { "max_size": 1 } },
                "crawl": { "handler": { "concurrency": 1 } }
            }
        }
    }));

    let mut saw_page_text = false;
    let mut pending_login_call: Option<Value> = None;
    let mut stopped_requested = false;
    let mut stopped_done = false;
    while !stopped_done {
        let msg = engine
            .next()
            .expect("engine must answer crawl and run.stop");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            let call_id = msg["id"].clone();
            let params = &msg["params"];
            let url = params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if url.ends_with("/login") {
                pending_login_call = Some(call_id);
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "read-page",
                    "method": "page.formats",
                    "params": { "page_id": params["page_id"], "formats": { "text": true } }
                }));
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "push-canary",
                    "method": "crawl_request.push",
                    "params": {
                        "run_id": params["run_id"],
                        "crawl_request_id": params["crawl_request"]["id"],
                        "lease_epoch": params["lease_epoch"],
                        "dataset": "items",
                        "records": [{ "payload": record_canary }]
                    }
                }));
            } else {
                if !stopped_requested {
                    stopped_requested = true;
                    engine.send(&json!({
                        "jsonrpc": "2.0",
                        "id": "stop",
                        "method": "run.stop",
                        "params": { "run_id": "canary-notif-run" }
                    }));
                }
                engine.send(&json!({ "jsonrpc": "2.0", "id": call_id, "result": {} }));
            }
        } else if msg.get("id") == Some(&json!("read-page")) {
            if let Some(text) = msg["result"]["text"].as_str()
                && text.contains(page_canary)
            {
                saw_page_text = true;
            }
        } else if msg.get("id") == Some(&json!("push-canary")) {
            assert!(
                msg.get("result").is_some(),
                "crawl_request.push failed: {msg}"
            );
            if let Some(call_id) = pending_login_call.take() {
                engine.send(&json!({ "jsonrpc": "2.0", "id": call_id, "result": {} }));
            }
        } else if msg.get("id") == Some(&json!("stop")) {
            assert_eq!(msg["result"]["lifecycle"], json!("stopped"), "{msg}");
            stopped_done = true;
        }
    }
    saw_page_text
}

fn assert_no_canary_leaks(
    canaries: &Canaries,
    deliveries: &[Vec<u8>],
    raw_forbidden: &[(&str, &str)],
) {
    for (idx, raw_delivery) in deliveries.iter().enumerate() {
        let label = format!("delivery-{idx}");
        let leaks = canaries
            .search(&[Output::Bytes {
                name: &label,
                bytes: raw_delivery,
            }])
            .unwrap();
        assert!(
            leaks.is_empty(),
            "delivery {idx} leaked canaries: {leaks:?}"
        );
        let text = String::from_utf8_lossy(raw_delivery);
        for (kind, needle) in raw_forbidden {
            assert!(
                !text.contains(needle),
                "delivery {idx} leaked {kind} canary"
            );
            let b64 = BASE64.encode(needle.as_bytes());
            assert!(
                !text.contains(&b64),
                "delivery {idx} leaked base64-encoded {kind} canary"
            );
        }
    }
}

/// A Run-end Notification delivery never carries a Session's cookies, Records
/// or page content, nor the webhook signing secret, proven by a canary search
/// across every delivered header and body (#1385, #3955).
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`
#[test]
fn notification_delivery_carries_no_session_cookie_record_page_content_or_secret() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let cookie_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let record_canary = format!("GF-RECORD-CANARY-{:016x}", env.seed());
    let page_canary = format!("GF-PAGE-TEXT-CANARY-{:016x}", env.seed() ^ 0x5A5A);
    let signing_secret_raw = canaries
        .plant(SecretKind::WebhookSigningSecret)
        .value()
        .to_owned();
    let signing_secret = format!("whsec_{}", BASE64.encode(signing_secret_raw.as_bytes()));

    let site = CanarySite::start(cookie_canary.clone(), page_canary.clone());
    let webhook = WebhookStandIn::start();
    let webhook_url = webhook.url();

    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:CANARY_HOOK_URL"

[settings.notifications.channels.ops.webhook]
secret = "env:CANARY_HOOK_SECRET"
"#,
    );

    let mut engine = attached_with(&env, None, |cmd| {
        cmd.env("CANARY_HOOK_URL", &webhook_url)
            .env("CANARY_HOOK_SECRET", &signing_secret);
    });

    let saw_page_text = drive_canary_crawl(&mut engine, &site, &record_canary, &page_canary);
    assert!(
        saw_page_text,
        "crawl handler must have observed the canary page text"
    );

    let cookies = site.seen_cookies.lock().unwrap().clone();
    assert!(
        cookies.iter().any(|c| c.contains(&cookie_canary)),
        "Session must have carried the canary cookie on /next: {cookies:?}"
    );
    let conn = crate::run_file(&env, "canary-notif-run");
    let stored_record: String = conn
        .query_row("SELECT data FROM records LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert!(
        stored_record.contains(&record_canary),
        "Run Dataset must hold the canary Record: {stored_record}"
    );

    let deliveries = webhook.deliveries.lock().unwrap().clone();
    assert!(
        !deliveries.is_empty(),
        "stopped crawl must deliver at least one attention Notification"
    );
    assert_no_canary_leaks(
        &canaries,
        &deliveries,
        &[
            ("cookie", cookie_canary.as_str()),
            ("record", record_canary.as_str()),
            ("page_text", page_canary.as_str()),
            ("signing_secret", signing_secret.as_str()),
            ("signing_secret_raw", signing_secret_raw.as_str()),
        ],
    );
}
