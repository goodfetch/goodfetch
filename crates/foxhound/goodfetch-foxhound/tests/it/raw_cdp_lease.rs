//! Raw CDP attaches bound to their work item's lease on Foxhound's executable
//! (ADRs 0003, 0017, 0087, 0089 and 0094; ticket #254).
//!
//! Proves:
//! - `page.lend()` on a crawl handler's page reserves its Session at once,
//!   waits for the Session's other work items (counting against the requesting
//!   lease), and fails with `attach_ended` + the lease's reason if that lease
//!   ends first (releasing the reservation).
//! - A second `page.lend()` on a reserved Session fails immediately with
//!   `session_reserved`.
//! - When the lease ends (`lease_released` or `lease_lost`), the attach is cut
//!   proactively, closes its WebSocket with the lease's reason, revokes its
//!   token, records the cut in the Audit log (`lent_page_ended`, chain intact),
//!   and keeps the Session out of the Session pool afterward.
//! - After a hard crash while an attach is open, a read-only reader finding no
//!   live writer (`run.progress`) shows the attach as `unconfirmed` without
//!   writing, and when an engine next takes the writer role (`run.abort`), it
//!   records `unconfirmed` in the Audit log.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test drives raw WebSocket client, local HTTP fixture, and killed engine process"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test uses TcpListener/TcpStream and AtomicBool for local fixture and raw WebSocket client"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::io::{BufRead as _, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_test_client::{Attached, Hello};
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, TestEnv, browser_cache};
use serde_json::{Value, json};

use crate::{FOXHOUND, attached_with};

/// Governor floors high enough that handler pages admit immediately even on a
/// busy host.
const ADMITTED_WHATEVER_THE_LOAD: &str =
    "governor.http.floor = 16\ngovernor.browser_page.floor = 16\n";

fn browser_engine(env: &TestEnv) -> Attached {
    env.user_configuration(ADMITTED_WHATEVER_THE_LOAD);
    let cache = browser_cache(env).expect("Playwright's Chrome for Testing is installed");
    attached_with(env, Some(Duration::from_secs(60)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    })
}

/// Minimal local HTTP server serving simple HTML pages on loopback.
struct LocalSite {
    address: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, content_type, body) = if path == "/robots.txt" {
                    (
                        "200 OK",
                        "text/plain",
                        "User-agent: *\nAllow: /\n".to_owned(),
                    )
                } else {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        format!(
                            "<!doctype html><html><head><title>{path}</title></head><body><h1>{path}</h1></body></html>"
                        ),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        Self {
            address: addr.to_string(),
            stop,
            thread: Some(thread),
        }
    }

    fn page(&self, path: &str) -> String {
        format!(
            "http://lend.test:{}{path}",
            self.address.split(':').nth(1).unwrap()
        )
    }

    fn settings(&self, extra: Value) -> Value {
        let ip = self.address.split(':').next().unwrap();
        let mut settings = json!({
            "fetch": { "tier": "browser" },
            "network": { "resolve": { "lend.test": [ip] } },
            "egress": { "private_ranges": ["lend.test"] },
            "politeness": { "domain": { "concurrency": 2, "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
        });
        if let (Some(obj), Value::Object(extra_obj)) = (settings.as_object_mut(), extra) {
            for (k, v) in extra_obj {
                obj.insert(k, v);
            }
        }
        settings
    }
}

impl Drop for LocalSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn rpc(engine: &mut Attached, id: &str, method: &str, params: &Value) -> Value {
    engine.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    loop {
        let msg = engine.next().expect("engine closed before replying");
        if msg.get("id") == Some(&json!(id)) {
            return msg;
        }
    }
}

/// Minimal RFC 6455 client over loopback TCP for raw CDP frames and Close frame
/// reason inspection.
struct WsClient {
    stream: TcpStream,
}

impl WsClient {
    fn connect(ws_url: &str, auth_header: &str) -> Result<Self, String> {
        let stripped = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("expected ws:// url, got {ws_url}"))?;
        let (host_port, path) = stripped
            .split_once('/')
            .map_or((stripped, "/"), |(hp, rest)| (hp, rest));
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        let mut stream = TcpStream::connect(host_port).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(25)))
            .map_err(|e| e.to_string())?;
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Authorization: {auth_header}\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("EOF during WebSocket handshake".to_owned());
            }
            head.push(byte[0]);
        }
        let head_str = String::from_utf8_lossy(&head);
        if !head_str.starts_with("HTTP/1.1 101") {
            return Err(format!("handshake refused: {head_str}"));
        }
        Ok(Self { stream })
    }

    fn send_text(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x81);
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).unwrap());
        } else {
            frame.push(0x80 | 0x7e);
            frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).unwrap();
    }

    fn read_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0_u8; 2];
        self.stream.read_exact(&mut hdr).ok()?;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7f;
        let len = match len_code.cmp(&126) {
            std::cmp::Ordering::Less => usize::from(len_code),
            std::cmp::Ordering::Equal => {
                let mut ext = [0_u8; 2];
                self.stream.read_exact(&mut ext).ok()?;
                usize::from(u16::from_be_bytes(ext))
            }
            std::cmp::Ordering::Greater => {
                let mut ext = [0_u8; 8];
                self.stream.read_exact(&mut ext).ok()?;
                usize::try_from(u64::from_be_bytes(ext)).ok()?
            }
        };
        let mask = if masked {
            let mut m = [0_u8; 4];
            self.stream.read_exact(&mut m).ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0_u8; len];
        self.stream.read_exact(&mut payload).ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Some((opcode, payload))
    }

    fn wait_for_close_reason(&mut self) -> Option<String> {
        loop {
            let (opcode, payload) = self.read_frame()?;
            if opcode == 0x8 {
                if payload.len() >= 2 {
                    return Some(String::from_utf8_lossy(&payload[2..]).into_owned());
                }
                return Some(String::new());
            }
        }
    }
}

/// Covers: story:3-44, story:3-45, operation:page.lend, error:session_reserved, error:attach_ended, operation:audit.export, operation:audit.verify
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end raw CDP lease scenario covering reservation, wait, refusal, cut, and retirement"
)]
fn raw_cdp_attach_reserves_session_waits_refuses_second_cuts_on_release_and_retires_from_pool() {
    let env = TestEnv::new();
    let site = LocalSite::start();
    let mut engine = browser_engine(&env);

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "raw-cdp-reserve-release",
            "seeds": [
                { "url": site.page("/a"), "label": "page" },
                { "url": site.page("/b"), "label": "page" },
                { "url": site.page("/c"), "label": "page" },
            ],
            "settings": site.settings(json!({
                "crawl": { "handler": { "concurrency": 2 } },
                "session": {
                    "pool": {
                        "max_size": 1,
                        "session_concurrency": 2,
                        "growth": "on_demand"
                    }
                }
            })),
            "labels": { "page": {} },
        }
    }));

    // Collect the first two concurrent handler requests sharing `session-1`.
    let mut handles = Vec::new();
    while handles.len() < 2 {
        let msg = engine.next().expect("engine closed before 2 handlers");
        if msg.get("id") == Some(&json!("start")) {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
        }
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            handles.push(msg);
        }
    }
    let h1 = &handles[0];
    let h2 = &handles[1];
    let s1 = h1["params"]["session"]["id"].as_str().unwrap().to_owned();
    let s2 = h2["params"]["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        s1, s2,
        "both initial requests must share the same pool Session"
    );
    let page1 = h1["params"]["page_id"].as_str().unwrap().to_owned();
    let page2 = h2["params"]["page_id"].as_str().unwrap().to_owned();
    let wid1 = h1["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Handler 1 calls `page.lend`: reserves `s1` immediately and WAITS for Handler 2!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "lend-1",
        "method": "page.lend",
        "params": { "page_id": page1 }
    }));

    // Give the reservation message a moment to enter the delivery loop, then have
    // Handler 2 request `page.lend` on the SAME reserved Session: MUST fail
    // immediately with `session_reserved`!
    std::thread::sleep(Duration::from_millis(150));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "lend-2",
        "method": "page.lend",
        "params": { "page_id": page2 }
    }));

    let lend2_reply = loop {
        let msg = engine.next().expect("engine closed before lend-2");
        if msg.get("id") == Some(&json!("lend-2")) {
            break msg;
        }
        assert_ne!(
            msg.get("id"),
            Some(&json!("lend-1")),
            "lend-1 must wait until Handler 2 finishes: {msg}"
        );
    };
    assert_eq!(
        lend2_reply["error"]["data"]["code"],
        json!("session_reserved"),
        "second attach on reserved Session must fail with session_reserved: {lend2_reply}"
    );

    // 2. Finish Handler 2 -> `lend-1` must now be GRANTED!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h2["id"],
        "result": { "records": [{ "dataset": "pages", "data": { "which": 2 } }] }
    }));
    let lend1_reply = loop {
        let msg = engine.next().expect("engine closed before lend-1");
        if msg.get("id") == Some(&json!("lend-1")) {
            break msg;
        }
    };
    let eid = lend1_reply["result"]["cdp_endpoint_id"]
        .as_str()
        .expect("lend-1 must succeed once Handler 2 finished")
        .to_owned();
    let ws_url = lend1_reply["result"]["url"].as_str().unwrap().to_owned();
    let auth = lend1_reply["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    // Connect over WebSocket and verify a CDP command works while the lease holds.
    let mut ws = WsClient::connect(&ws_url, &auth).expect("WebSocket handshake must succeed");
    ws.send_text(r#"{"id":1,"method":"Browser.getVersion","params":{}}"#);
    let (opcode, payload) = ws.read_frame().expect("must get Browser.getVersion answer");
    assert_eq!(opcode, 0x1);
    let reply: Value = serde_json::from_slice(&payload).unwrap();
    assert!(
        reply.get("result").is_some(),
        "expected CDP result: {reply}"
    );

    // 3. Finish Handler 1 (releasing its lease while attach is open) -> attach
    //    MUST be proactively cut with `lease_released`, WS closed with
    //    `lease_released`, and old token rejected on reconnect!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h1["id"],
        "result": { "records": [{ "dataset": "pages", "data": { "which": 1 } }] }
    }));

    let close_reason = ws
        .wait_for_close_reason()
        .expect("WebSocket must close when lease is released");
    assert_eq!(close_reason, "lease_released");
    assert!(
        WsClient::connect(&ws_url, &auth).is_err(),
        "reconnect with revoked token after lease_released must be refused"
    );

    // 4. Third seed `/c` must NOT reuse `s1` (Session stays out of Session pool
    //    after raw CDP attach)!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "report-1",
        "method": "run.report",
        "params": { "run_id": "raw-cdp-reserve-release" }
    }));
    let mut h3_session = None;
    loop {
        let msg = engine.next().expect("engine closed before crawl finished");
        if msg.get("id") == Some(&json!("report-1")) {
            assert!(
                msg.get("result").is_some(),
                "crawl must finish cleanly: {msg}"
            );
            break;
        }
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            let sess = msg["params"]["session"]["id"].as_str().unwrap().to_owned();
            h3_session = Some(sess);
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": { "records": [{ "dataset": "pages", "data": { "which": 3 } }] }
            }));
        }
    }
    let s3 = h3_session.expect("third seed must be handled");
    assert_ne!(
        s3, s1,
        "Session `{s1}` must stay out of the Session pool after raw CDP attach; got `{s3}`"
    );

    // 5. Audit log must record both attach and `lease_released` cut, and stay intact!
    let exported = rpc(&mut engine, "audit-export", "audit.export", &json!({}));
    let entries = exported["result"]["entries"].as_array().unwrap();
    let attached = entries.iter().any(|e| {
        e["kind"] == json!("lent_page_attached") && e["details"]["cdp_endpoint_id"] == json!(eid)
    });
    let ended = entries.iter().any(|e| {
        e["kind"] == json!("lent_page_ended")
            && e["details"]["cdp_endpoint_id"] == json!(eid)
            && e["details"]["reason"] == json!("lease_released")
            && e["details"]["work_item_id"] == json!(wid1)
    });
    assert!(
        attached,
        "Audit log must contain lent_page_attached: {entries:?}"
    );
    assert!(
        ended,
        "Audit log must contain lent_page_ended(lease_released): {entries:?}"
    );
    let verified = rpc(&mut engine, "audit-verify", "audit.verify", &json!({}));
    assert_eq!(verified["result"]["intact"], json!(true), "{verified}");
    engine.finish();
}

/// Covers: story:3-44, story:3-45, operation:page.lend, error:attach_ended, operation:audit.export, operation:audit.verify
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end raw CDP lease scenario covering wait expiry and active attach lease_lost cut"
)]
fn raw_cdp_attach_fails_with_attach_ended_if_lease_expires_while_waiting_and_cuts_with_lease_lost()
{
    let env = TestEnv::new();
    let site = LocalSite::start();
    let mut engine = browser_engine(&env);

    // Part A: lease expires while waiting for another work item on the Session.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-wait",
        "method": "crawl.start",
        "params": {
            "run_id": "raw-cdp-wait-expire",
            "seeds": [
                { "url": site.page("/w1"), "label": "page" },
                { "url": site.page("/w2"), "label": "page" },
            ],
            "settings": site.settings(json!({
                "timeout": { "handler": 600 },
                "crawl": { "handler": { "concurrency": 2 }, "retry": { "max": 0 } },
                "session": {
                    "pool": {
                        "max_size": 1,
                        "session_concurrency": 2,
                        "growth": "on_demand"
                    }
                }
            })),
            "labels": { "page": {} },
        }
    }));

    let mut handles = Vec::new();
    while handles.len() < 2 {
        let msg = engine.next().expect("engine closed before 2 handlers");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            handles.push(msg);
        }
    }
    let page1 = handles[0]["params"]["page_id"].as_str().unwrap().to_owned();
    let wid1 = handles[0]["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Request `page.lend` while work item 2 holds the Session; let lease expire!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "lend-wait",
        "method": "page.lend",
        "params": { "page_id": page1 }
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "report-wait",
        "method": "run.report",
        "params": { "run_id": "raw-cdp-wait-expire" }
    }));

    let mut lend_reply = None;
    let mut crawl_done = false;
    while lend_reply.is_none() || !crawl_done {
        let msg = engine.next().expect("engine closed before wait-expire");
        if msg.get("id") == Some(&json!("lend-wait")) {
            lend_reply = Some(msg);
        } else if msg.get("id") == Some(&json!("report-wait")) {
            crawl_done = true;
        }
    }
    let lend_reply = lend_reply.unwrap();
    assert_eq!(
        lend_reply["error"]["data"]["code"],
        json!("attach_ended"),
        "waiting lend whose lease expires must fail with attach_ended: {lend_reply}"
    );
    assert_eq!(
        lend_reply["error"]["data"]["reason"],
        json!("lease_lost"),
        "attach_ended must carry lease_lost: {lend_reply}"
    );
    assert_eq!(
        lend_reply["error"]["data"]["work_item_id"],
        json!(wid1),
        "attach_ended must name the work item: {lend_reply}"
    );

    // Part B: lease expires while an attach is ALREADY open -> cuts with `lease_lost`.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-open",
        "method": "crawl.start",
        "params": {
            "run_id": "raw-cdp-open-expire",
            "seeds": [
                { "url": site.page("/open"), "label": "page" },
            ],
            "settings": site.settings(json!({
                "timeout": { "handler": 800 },
                "crawl": { "handler": { "concurrency": 1 }, "retry": { "max": 0 } },
            })),
            "labels": { "page": {} },
        }
    }));

    let h = loop {
        let msg = engine.next().expect("engine closed before open handler");
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    let open_page = h["params"]["page_id"].as_str().unwrap().to_owned();
    let open_wid = h["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "lend-open",
        "method": "page.lend",
        "params": { "page_id": open_page }
    }));
    let opened = loop {
        let msg = engine.next().expect("engine closed before lend-open");
        if msg.get("id") == Some(&json!("lend-open")) {
            break msg;
        }
    };
    let eid = opened["result"]["cdp_endpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws_url = opened["result"]["url"].as_str().unwrap().to_owned();
    let auth = opened["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut ws = WsClient::connect(&ws_url, &auth).expect("WebSocket handshake must succeed");
    let close_reason = ws
        .wait_for_close_reason()
        .expect("WebSocket must close on lease_lost");
    assert_eq!(close_reason, "lease_lost");

    let _ = rpc(
        &mut engine,
        "report-open",
        "run.report",
        &json!({ "run_id": "raw-cdp-open-expire" }),
    );

    let exported = rpc(&mut engine, "audit-export-2", "audit.export", &json!({}));
    let entries = exported["result"]["entries"].as_array().unwrap();
    let ended = entries.iter().any(|e| {
        e["kind"] == json!("lent_page_ended")
            && e["details"]["cdp_endpoint_id"] == json!(eid)
            && e["details"]["reason"] == json!("lease_lost")
            && e["details"]["work_item_id"] == json!(open_wid)
    });
    assert!(
        ended,
        "Audit log must record lent_page_ended(lease_lost): {entries:?}"
    );
    let verified = rpc(&mut engine, "audit-verify-2", "audit.verify", &json!({}));
    assert_eq!(verified["result"]["intact"], json!(true), "{verified}");
    engine.finish();
}

/// Covers: story:3-44, story:3-45, operation:page.lend, operation:run.progress, operation:run.abort, operation:audit.export, operation:audit.verify
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end crash-recovery scenario covering read-only unconfirmed display and takeover audit entry"
)]
fn raw_cdp_attach_after_crash_shows_unconfirmed_read_only_and_records_unconfirmed_on_takeover() {
    let env = TestEnv::new();
    env.user_configuration(ADMITTED_WHATEVER_THE_LOAD);
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let site = LocalSite::start();
    let run_id = "raw-cdp-crash-unconfirmed";

    // 1. Spawn a raw Foxhound attached-engine process, lend a handler page, and
    //    hard-kill (`kill()`) the process while the attach is open!
    let mut cmd = env.process_command(FOXHOUND);
    cmd.arg("attached-engine")
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = std::io::BufReader::new(stdout);
    let mut send_raw = |msg: &Value| {
        let mut line = serde_json::to_vec(msg).unwrap();
        line.push(b'\n');
        stdin.write_all(&line).unwrap();
        stdin.flush().unwrap();
    };
    let mut recv_raw = || -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "crashed engine exited prematurely");
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                return v;
            }
        }
    };

    send_raw(&Hello::needing(Product::Foxhound).id("hello").message());
    let _ = recv_raw();
    send_raw(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": [{ "url": site.page("/crash"), "label": "page" }],
            "settings": site.settings(json!({
                "crawl": { "handler": { "concurrency": 1 } }
            })),
            "labels": { "page": {} },
            "datasets": [{ "name": "pages" }],
        }
    }));

    let handle = loop {
        let msg = recv_raw();
        if msg.get("id") == Some(&json!("start")) {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
        }
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    let page_id = handle["params"]["page_id"].as_str().unwrap().to_owned();
    let wid = handle["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    send_raw(&json!({
        "jsonrpc": "2.0",
        "id": "lend-crash",
        "method": "page.lend",
        "params": { "page_id": page_id }
    }));
    let opened = loop {
        let msg = recv_raw();
        if msg.get("id") == Some(&json!("lend-crash")) {
            break msg;
        }
    };
    let eid = opened["result"]["cdp_endpoint_id"]
        .as_str()
        .expect("page.lend must succeed before simulated crash")
        .to_owned();

    // Hard-kill the engine before any cut is recorded!
    child.kill().unwrap();
    let _ = child.wait();
    drop(stdin);
    drop(reader);

    // 2. A fresh read-only reader (`run.progress`) finds no live writer and
    //    shows the open attach as `unconfirmed` WITHOUT writing to the Audit log!
    let mut reader_engine = browser_engine(&env);
    let progress = rpc(
        &mut reader_engine,
        "prog",
        "run.progress",
        &json!({ "run_id": run_id }),
    );
    assert_eq!(progress["result"]["writer"], json!("none"), "{progress}");
    let attaches = progress["result"]["raw_cdp_attaches"]
        .as_array()
        .expect("run.progress must list raw_cdp_attaches");
    assert!(
        attaches.iter().any(|a| {
            a["attach_id"] == json!(eid)
                && a["work_item_id"] == json!(wid)
                && a["cut_reason"] == json!("unconfirmed")
        }),
        "reader with no live writer must show unclosed attach as unconfirmed: {attaches:?}"
    );

    let before_takeover = rpc(
        &mut reader_engine,
        "audit-before",
        "audit.export",
        &json!({}),
    );
    let before_entries = before_takeover["result"]["entries"].as_array().unwrap();
    assert!(
        !before_entries.iter().any(|e| {
            e["kind"] == json!("lent_page_ended") && e["details"]["cdp_endpoint_id"] == json!(eid)
        }),
        "read-only reader must NOT write lent_page_ended into Audit log: {before_entries:?}"
    );

    // 3. Taking the writer role (`run.abort`) reconciles the unclosed attach by
    //    recording `lent_page_ended` with reason `unconfirmed` in the Audit log!
    let aborted = rpc(
        &mut reader_engine,
        "abort",
        "run.abort",
        &json!({ "run_id": run_id }),
    );
    assert!(
        aborted.get("result").is_some(),
        "run.abort must succeed: {aborted}"
    );

    let after_takeover = rpc(
        &mut reader_engine,
        "audit-after",
        "audit.export",
        &json!({}),
    );
    let after_entries = after_takeover["result"]["entries"].as_array().unwrap();
    assert!(
        after_entries.iter().any(|e| {
            e["kind"] == json!("lent_page_ended")
                && e["details"]["cdp_endpoint_id"] == json!(eid)
                && e["details"]["reason"] == json!("unconfirmed")
                && e["details"]["work_item_id"] == json!(wid)
        }),
        "next writer taking lock + run epoch must record unconfirmed cut in Audit log: {after_entries:?}"
    );
    let verified = rpc(
        &mut reader_engine,
        "audit-verify",
        "audit.verify",
        &json!({}),
    );
    assert_eq!(verified["result"]["intact"], json!(true), "{verified}");
    reader_engine.finish();
}
