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

/// Covers: `story:3-44`, `story:3-45`, `operation:page.lend`, `error:session_reserved`, `operation:audit.export`, `operation:audit.verify`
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
    let wid2 = h2["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Both concurrent handlers on `s1` call `page.lend` without sleeping:
    //    one reserves `s1` and waits for the other to finish, while the second
    //    MUST fail immediately with `session_reserved`!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "lend-1",
        "method": "page.lend",
        "params": { "page_id": page1 }
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "lend-2",
        "method": "page.lend",
        "params": { "page_id": page2 }
    }));

    let first_reply = loop {
        let msg = engine
            .next()
            .expect("engine closed before first lend reply");
        if msg.get("id") == Some(&json!("lend-1")) || msg.get("id") == Some(&json!("lend-2")) {
            break msg;
        }
    };
    assert_eq!(
        first_reply["error"]["data"]["code"],
        json!("session_reserved"),
        "second attach on reserved Session must fail with session_reserved while the other waits: {first_reply}"
    );
    let (winner_lend_id, winner_handler, loser_handler, wid1) =
        if first_reply.get("id") == Some(&json!("lend-2")) {
            ("lend-1", h1, h2, wid1)
        } else {
            ("lend-2", h2, h1, wid2)
        };

    // 2. Finish the non-reserving handler -> the reserving `page.lend` must now be GRANTED!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": loser_handler["id"],
        "result": { "records": [{ "dataset": "pages", "data": { "which": 2 } }] }
    }));
    let lend1_reply = loop {
        let msg = engine.next().expect("engine closed before winning lend");
        if msg.get("id") == Some(&json!(winner_lend_id)) {
            break msg;
        }
    };
    let h1 = winner_handler;
    let eid = lend1_reply["result"]["cdp_endpoint_id"]
        .as_str()
        .expect("winning lend must succeed once sibling handler finished")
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

/// Covers: `story:3-44`, `story:3-45`, `operation:page.lend`, `error:attach_ended`, `operation:audit.export`, `operation:audit.verify`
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

/// Covers: `story:3-44`, `story:3-45`, `operation:run.progress`, `operation:run.abort`, `operation:audit.export`, `operation:audit.verify`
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

struct BrowserHostGuard {
    child: std::process::Child,
    ready: goodfetch_protocol::page::browser_host::BrowserHostReady,
}

impl BrowserHostGuard {
    fn start(host_env: &TestEnv, browsers: &std::path::Path, token_path: &std::path::Path) -> Self {
        let mut child = std::process::Command::new(FOXHOUND)
            .env_clear()
            .envs(host_env.env())
            .env(BROWSERS_PATH_VARIABLE, browsers)
            .args([
                "browser-host",
                "--listen",
                "127.0.0.1:0",
                "--token-file",
                token_path.to_str().unwrap(),
                "--allow-raw-cdp",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn goodfetch-foxhound browser-host");
        let stdout = child.stdout.take().expect("browser-host stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut ready_line = String::new();
        let n = reader
            .read_line(&mut ready_line)
            .expect("read BrowserHostReady");
        if n == 0 {
            let mut stderr_text = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr_text);
            }
            let _ = child.wait();
            panic!("browser-host exited before printing BrowserHostReady; stderr: {stderr_text}");
        }
        let ready: goodfetch_protocol::page::browser_host::BrowserHostReady =
            serde_json::from_str(ready_line.trim()).expect("valid BrowserHostReady JSON");
        std::thread::spawn(move || {
            let mut sink = String::new();
            let _ = reader.read_to_string(&mut sink);
        });
        Self { child, ready }
    }

    fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for BrowserHostGuard {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Regression for S1: a remote Browser host page opened inside a crawl handler
/// binds the work item's `LeaseCheck` (`RemoteSessions::bind_page_lease`), so
/// `page.lend()` forwards grant + cut over `$/attach_lease`, cuts the remote
/// WebSocket with `lease_released` when the handler finishes, and records
/// `unconfirmed` in Run state and the Audit log if the Browser host link drops
/// while an attach is open.
///
/// Covers: `story:3-44`, `story:5-109`, `operation:page.lend`, `operation:audit.export`, `operation:audit.verify`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Browser host raw CDP lease scenario covering grant, cut on release, and link-drop unconfirmed"
)]
fn remote_browser_host_page_lend_binds_crawl_lease_cuts_on_release_and_records_unconfirmed_on_link_drop()
 {
    let site = LocalSite::start();
    let ip = site.address.split(':').next().unwrap().to_owned();
    let host_env = TestEnv::new();
    host_env.user_configuration(&format!(
        "{ADMITTED_WHATEVER_THE_LOAD}egress.private_ranges = [\"{ip}/32\"]\n"
    ));
    let token_path = host_env.folder().join("bh-lease.token");
    std::fs::write(&token_path, "remote-lease-test-token-not-a-secret").unwrap();
    let browsers = browser_cache(&host_env).expect("Playwright's Chrome for Testing is installed");

    // 1. Remote Browser host #1: crawl handler opens a remote page, lends it,
    //    executes CDP over WebSocket, and finishes the handler -> lease release
    //    sends `$/attach_lease` Cut, closing WS with `lease_released` and
    //    recording `lent_page_ended` (`reason = lease_released`).
    let host1 = BrowserHostGuard::start(&host_env, &browsers, &token_path);
    let env1 = TestEnv::new();
    env1.user_configuration(&format!(
        "{ADMITTED_WHATEVER_THE_LOAD}browser.host = {{ address = \"{}\", token_file = \"{}\" }}\n",
        host1.ready.address,
        token_path.display()
    ));
    let mut engine1 = attached_with(&env1, Some(Duration::from_secs(60)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &browsers);
    });
    let mut settings = site.settings(json!({
        "crawl": { "handler": { "concurrency": 1 } },
    }));
    settings["fetch"] = json!({ "tier": "http" });
    engine1.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-1",
        "method": "crawl.start",
        "params": {
            "run_id": "remote-cdp-lease-release",
            "seeds": [{ "url": site.page("/one"), "label": "page" }],
            "settings": settings,
            "labels": { "page": {} },
        }
    }));
    let h1 = loop {
        let msg = engine1.next().expect("engine1 closed before h1");
        if msg.get("id") == Some(&json!("start-1")) {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
        }
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    let wid1 = h1["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let remote_page1 = rpc(
        &mut engine1,
        "new-page-1",
        "run.new_page",
        &json!({
            "run_id": "remote-cdp-lease-release",
            "attempt": {
                "crawl_request_id": wid1,
                "lease_epoch": h1["params"]["lease_epoch"],
            },
        }),
    );
    let rpid1 = remote_page1["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("remote run.new_page must succeed: {remote_page1}"))
        .to_owned();
    let lent1 = rpc(
        &mut engine1,
        "lend-remote-1",
        "page.lend",
        &json!({ "page_id": rpid1 }),
    );
    let eid1 = lent1["result"]["cdp_endpoint_id"]
        .as_str()
        .unwrap_or_else(|| panic!("remote page.lend must succeed: {lent1}"))
        .to_owned();
    let ws_url1 = lent1["result"]["url"].as_str().unwrap().to_owned();
    let auth1 = lent1["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut ws1 = WsClient::connect(&ws_url1, &auth1).expect("connect to remote Browser host WS");
    ws1.send_text(r#"{"id":1,"method":"Browser.getVersion","params":{}}"#);
    let (opcode, payload) = ws1.read_frame().expect("Browser.getVersion frame");
    assert_eq!(opcode, 0x1);
    assert!(String::from_utf8_lossy(&payload).contains("\"product\""));

    // Finishing handler 1 releases its lease -> engine sends `$/attach_lease`
    // Cut -> Browser host closes WS1 with `lease_released` and mirrors `$/attach_cut`!
    engine1.send(&json!({
        "jsonrpc": "2.0",
        "id": h1["id"],
        "result": { "records": [{ "dataset": "pages", "data": { "which": 1 } }] }
    }));
    let close_reason = ws1
        .wait_for_close_reason()
        .expect("remote Browser host WebSocket must close when handler lease releases");
    assert!(
        close_reason.contains("lease_released"),
        "expected lease_released close reason, got: {close_reason:?}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let exported = rpc(&mut engine1, "audit-check-1", "audit.export", &json!({}));
        let entries = exported["result"]["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if entries.iter().any(|e| {
            e["kind"] == json!("lent_page_ended")
                && e["details"]["cdp_endpoint_id"] == json!(eid1)
                && e["details"]["reason"] == json!("lease_released")
                && e["details"]["work_item_id"] == json!(wid1)
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected remote lease_released ({eid1}/{wid1}) in Audit log, got: {entries:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let verified1 = rpc(&mut engine1, "audit-verify-1", "audit.verify", &json!({}));
    assert_eq!(verified1["result"]["intact"], json!(true), "{verified1}");
    engine1.finish();
    drop(host1);

    // 2. Remote Browser host #2: crawl handler opens a remote page, lends it,
    //    and we hard-kill the Browser host -> engine MUST record `unconfirmed`
    //    in Run state & Audit log!
    let mut host2 = BrowserHostGuard::start(&host_env, &browsers, &token_path);
    let env2 = TestEnv::new();
    env2.user_configuration(&format!(
        "{ADMITTED_WHATEVER_THE_LOAD}browser.host = {{ address = \"{}\", token_file = \"{}\" }}\n",
        host2.ready.address,
        token_path.display()
    ));
    let mut engine2 = attached_with(&env2, Some(Duration::from_secs(60)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &browsers);
    });
    engine2.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-2",
        "method": "crawl.start",
        "params": {
            "run_id": "remote-cdp-lease-drop",
            "seeds": [{ "url": site.page("/two"), "label": "page" }],
            "settings": settings,
            "labels": { "page": {} },
        }
    }));
    let h2 = loop {
        let msg = engine2.next().expect("engine2 closed before h2");
        if msg.get("id") == Some(&json!("start-2")) {
            assert!(msg.get("result").is_some(), "crawl.start 2 failed: {msg}");
        }
        if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            break msg;
        }
    };
    let wid2 = h2["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let remote_page2 = rpc(
        &mut engine2,
        "new-page-2",
        "run.new_page",
        &json!({
            "run_id": "remote-cdp-lease-drop",
            "attempt": {
                "crawl_request_id": wid2,
                "lease_epoch": h2["params"]["lease_epoch"],
            },
        }),
    );
    let rpid2 = remote_page2["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("second remote run.new_page must succeed: {remote_page2}"))
        .to_owned();
    let lent2 = rpc(
        &mut engine2,
        "lend-remote-2",
        "page.lend",
        &json!({ "page_id": rpid2 }),
    );
    let eid2 = lent2["result"]["cdp_endpoint_id"]
        .as_str()
        .unwrap_or_else(|| panic!("second remote page.lend must succeed: {lent2}"))
        .to_owned();

    host2.kill_now();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let exported = rpc(&mut engine2, "audit-check-2", "audit.export", &json!({}));
        let entries = exported["result"]["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if entries.iter().any(|e| {
            e["kind"] == json!("lent_page_ended")
                && e["details"]["cdp_endpoint_id"] == json!(eid2)
                && e["details"]["reason"] == json!("unconfirmed")
                && e["details"]["work_item_id"] == json!(wid2)
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected link-drop unconfirmed ({eid2}/{wid2}) in Audit log, got: {entries:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    engine2.send(&json!({
        "jsonrpc": "2.0",
        "id": h2["id"],
        "result": { "records": [{ "dataset": "pages", "data": { "which": 2 } }] }
    }));
    let verified2 = rpc(&mut engine2, "audit-verify-2", "audit.verify", &json!({}));
    assert_eq!(verified2["result"]["intact"], json!(true), "{verified2}");
    engine2.finish();
}

/// Top-level browser processes launched for `env` (excluding Chromium helper
/// subprocesses with `--type=`).
#[cfg(unix)]
fn browser_pids(env: &TestEnv) -> Vec<u32> {
    let name = env.folder().file_name().unwrap().to_string_lossy();
    let marker = name.rsplit(' ').next().unwrap().to_owned();
    let listed = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| {
            line.contains(&marker) && line.contains("--user-data-dir=") && !line.contains("--type=")
        })
        .filter_map(|line| line.trim_start().split_once(' ')?.0.parse().ok())
        .collect()
}

/// A browser holding a page under a raw CDP attach bound to its work item's
/// lease (`page.lend()`) is NOT recycled while the attach is open even after
/// crossing `governor.browser.recycle_pages`, and is recycled once the attach
/// ends with its work item's lease (ADR 0040, SA-09).
///
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `operation:page.lend`
#[test]
fn a_browser_held_by_a_lease_bound_raw_cdp_attach_is_recycled_only_once_the_attach_ends() {
    let env = TestEnv::new();
    let site = LocalSite::start();
    let mut engine = browser_engine(&env);
    let run_id = "raw-cdp-pool-hold";

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": [
                { "url": site.page("/a"), "label": "page" },
                { "url": site.page("/b"), "label": "page" },
                { "url": site.page("/c"), "label": "page" },
                { "url": site.page("/d"), "label": "page" },
                { "url": site.page("/e"), "label": "page" },
            ],
            "settings": site.settings(json!({
                "browser": { "cdp_command_log": true },
                "crawl": {
                    "handler": { "concurrency": 2 },
                    "browser": { "page_reuse": false },
                },
                "governor": {
                    "browser": {
                        "contexts_per_process": 8,
                        "recycle_pages": 3,
                    }
                },
                "session": {
                    "pool": {
                        "max_size": 2,
                        "session_concurrency": 1,
                        "growth": "on_demand"
                    }
                }
            })),
            "labels": { "page": {} },
        }
    }));

    let next_handler = |engine: &mut Attached| -> Value {
        loop {
            let msg = engine.next().expect("engine closed before handler request");
            if msg.get("id") == Some(&json!("start")) {
                assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
            }
            if msg.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
                return msg;
            }
        }
    };

    // 1. First two concurrent handlers open on two Sessions sharing browser 1 (`served = 2`).
    let h1 = next_handler(&mut engine);
    let h2 = next_handler(&mut engine);
    let page1 = h1["params"]["page_id"].as_str().unwrap().to_owned();
    #[cfg(unix)]
    let pids_initial = browser_pids(&env);
    #[cfg(unix)]
    assert_eq!(
        pids_initial.len(),
        1,
        "both Sessions must share browser 1: {pids_initial:?}"
    );

    // 2. Handler 1 lends its page (bound to its work item's lease) -> `PageHold::Held` on browser 1.
    let lent = rpc(
        &mut engine,
        "lend-hold",
        "page.lend",
        &json!({ "page_id": page1 }),
    );
    let ws_url = lent["result"]["url"]
        .as_str()
        .unwrap_or_else(|| panic!("page.lend must succeed: {lent}"))
        .to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut ws = WsClient::connect(&ws_url, &auth).expect("WebSocket handshake must succeed");

    // 3. Finish handler 2 -> seed 3 opens in browser 1 (`served = 3 >= recycle_pages = 3`),
    //    then finish handler 3 -> seed 4 ALSO opens in browser 1 because the attach holds it.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h2["id"],
        "result": {}
    }));
    let h3 = next_handler(&mut engine);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h3["id"],
        "result": {}
    }));
    let h4 = next_handler(&mut engine);

    // While the attach holds browser 1 past `recycle_pages = 3`: still only 1 browser
    // process (no replacement browser launched) and the lent CDP connection stays live.
    #[cfg(unix)]
    let pids_while_held = browser_pids(&env);
    ws.send_text(r#"{"id":1,"method":"Browser.getVersion","params":{}}"#);
    let (opcode, payload) = ws
        .read_frame()
        .expect("lent CDP session must stay live while held past recycle_pages");
    assert_eq!(opcode, 0x1);
    let version: Value = serde_json::from_slice(&payload).unwrap();
    assert!(version.get("result").is_some(), "{version}");

    // 4. Finish handler 1 while handler 4 stays open -> its work item lease ends
    //    (`lease_released`), cutting the attach and dropping the pool hold so browser 1
    //    retires immediately. Handler 5 cannot be dispatched until handler 1's teardown
    //    (including attach teardown and pool-hold release) finishes, so handler 5 opens
    //    in replacement browser 2 while handler 4 is still open on retiring browser 1.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h1["id"],
        "result": {}
    }));
    let close_reason = ws
        .wait_for_close_reason()
        .expect("WebSocket must close when work item lease ends");
    assert_eq!(close_reason, "lease_released");

    let h5 = next_handler(&mut engine);

    // 5. Finish handler 4 -> retiring browser 1 has no open pages left and closes,
    //    leaving only replacement browser 2 serving handler 5.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h4["id"],
        "result": {}
    }));
    #[cfg(unix)]
    let pids_after_release = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let pids = browser_pids(&env);
            if (pids.len() == 1 && pids != pids_initial) || std::time::Instant::now() >= deadline {
                break pids;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": h5["id"],
        "result": {}
    }));
    let report = rpc(
        &mut engine,
        "report",
        "run.report",
        &json!({ "run_id": run_id }),
    );
    assert_eq!(
        report["result"]["lifecycle"],
        json!("finished"),
        "crawl must finish cleanly: {report}"
    );
    engine.finish();

    let contexts_after_release = goodfetch_test_client::contexts_created(&env, run_id);
    assert!(
        contexts_after_release >= 3,
        "after attach ends, browser 1 must recycle and open a replacement context: {contexts_after_release}"
    );
    #[cfg(unix)]
    assert_eq!(
        (
            pids_while_held == pids_initial,
            pids_after_release.len(),
            pids_after_release != pids_initial,
        ),
        (true, 1, true),
        "initial={pids_initial:?} while_held={pids_while_held:?} after_release={pids_after_release:?}"
    );
}
