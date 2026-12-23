//! Lost-login recovery ladder, typed `logged_out` with chained `login_error`,
//! 2-recovery-per-page cap, fast unattended failure (`human_pause: false`,
//! `agent: false`), and Golden scenario 04 (`J-053`) checks (ADRs 0006, 0015,
//! 0056, 0063, 0075, 0092 and 0100; ticket #747).
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests start a local HTTP server and inspect Run trace / Saved identity files on disk"
)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::{Attached, Hello, HomeLayout};
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, TestEnv, browser_cache};
use serde_json::{Value, json};

use crate::COLLIE;
use crate::page::{BROWSER_DEADLINE, opened};

/// Minimal HTTP server with `/account` (requires `auth=valid` cookie, else
/// redirects 302 to `/login`), `/login` (login form), and `POST /auth/refresh`
/// (sets `auth=valid` cookie).
struct AuthSite {
    port: u16,
}

impl AuthSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                std::thread::spawn(move || serve_auth(stream));
            }
        });
        Self { port }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

fn serve_auth(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");
    let has_cookie = lines.any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("cookie:") && lower.contains("auth=valid")
    });

    if path == "/auth/refresh" && method == "POST" {
        let body = r#"{"ok":true}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: auth=valid; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    } else if path == "/home" {
        let body = r#"<!doctype html><html><body><a id="go-account" href="/account">Account</a></body></html>"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    } else if path == "/account" {
        if has_cookie {
            let body = "<!doctype html><html><body><h1>Account Dashboard</h1></body></html>";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        } else {
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    } else {
        let body = "<!doctype html><html><body><form id=\"login\"><input type=\"password\" name=\"pw\"><button type=\"submit\">Sign in</button></form></body></html>";
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

fn start_engine(env: &TestEnv, cache: &Path) -> Attached {
    start_engine_with_surface(env, cache, Surface::SdkTypescript)
}

fn start_engine_with_surface(env: &TestEnv, cache: &Path, surface: Surface) -> Attached {
    let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(BROWSERS_PATH_VARIABLE, cache);
    });
    engine.send(&Hello::needing(Product::Collie).surface(surface).message());
    let _ = engine.next();
    engine
}

fn wait_for_pause_in_progress(engine: &mut Attached, run_id: &str, mut next_id: u64) {
    let mut after: Option<Value> = None;
    loop {
        let req_id = next_id;
        next_id += 1;
        let params = match &after {
            Some(pos) => json!({ "run_id": run_id, "after": pos }),
            None => json!({ "run_id": run_id }),
        };
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "run.progress",
            "params": params,
        }));
        let reply = loop {
            let msg = engine.next().unwrap();
            if msg["id"] == req_id {
                break msg;
            }
        };
        if reply["result"]["pauses"]
            .as_array()
            .is_some_and(|pauses| !pauses.is_empty())
        {
            return;
        }
        after = reply["result"].get("position").cloned();
    }
}

fn read_provenance(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// Covers: `story:5-80`, `story:5-81`, `error:logged_out`, `setting:session.recovery.refresh`, `setting:session.recovery.agent`
#[test]
fn declared_refresh_recovers_up_to_two_times_per_page_and_exhausted_ladder_reports_all_steps() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = AuthSite::start();
    let mut engine = start_engine(&env, &cache);

    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "refresh-cap",
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" },
                    },
                    "recovery": {
                        "refresh": { "url": site.url("/auth/refresh"), "method": "POST" },
                        "agent": false,
                        "human_pause": false,
                    }
                }
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    let session_id = engine.ask(2, "run.new_session", &json!({ "run_id": "refresh-cap" }))
        ["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));

    // 1st expiry -> recovered by `session.recovery.refresh` (1/2).
    let nav1 = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("/account") }),
    );
    assert!(
        nav1["error"].is_null(),
        "1st refresh recovery failed: {nav1}"
    );

    // Clear cookies -> 2nd expiry -> recovered by `session.recovery.refresh` (2/2).
    let cleared1 = engine.ask(
        5,
        "session.clear_cookies",
        &json!({ "session_id": session_id }),
    );
    assert!(cleared1["error"].is_null());
    let nav2 = engine.ask(
        6,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("/account") }),
    );
    assert!(
        nav2["error"].is_null(),
        "2nd refresh recovery failed: {nav2}"
    );

    // Clear cookies -> 3rd expiry -> exceeds max 2 recoveries per page, raises `logged_out` fast!
    let cleared2 = engine.ask(
        7,
        "session.clear_cookies",
        &json!({ "session_id": session_id }),
    );
    assert!(cleared2["error"].is_null());
    let nav3 = engine.ask(
        8,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("/account") }),
    );
    assert_eq!(
        nav3["error"]["data"]["code"], "logged_out",
        "expected logged_out: {nav3}"
    );
    assert_eq!(nav3["error"]["data"]["recoveries"], 2);
    let steps = nav3["error"]["data"]["steps"].as_array().unwrap();
    assert_eq!(
        steps.len(),
        5,
        "all 5 ladder steps must be listed: {steps:?}"
    );
    assert_eq!(steps[0]["step"], "refresh");
    assert_eq!(steps[0]["outcome"], "skipped");
    assert_eq!(steps[3]["step"], "agent");
    assert!(
        steps[3]["reason"]
            .as_str()
            .unwrap()
            .contains("session.recovery.agent")
    );
    assert_eq!(steps[4]["step"], "human_pause");
    assert!(
        steps[4]["reason"]
            .as_str()
            .unwrap()
            .contains("session.recovery.human_pause")
    );

    let _ = engine.ask(9, "run.finish", &json!({ "run_id": "refresh-cap" }));
    let _ = engine.finish();

    let provenance = read_provenance(&env, "refresh-cap");
    let recovered: Vec<&Value> = provenance
        .iter()
        .filter(|entry| entry["action"] == "login_recovered" && entry["step"] == "refresh")
        .collect();
    assert_eq!(
        recovered.len(),
        2,
        "Provenance must record the two refresh recoveries: {provenance:?}"
    );
}

/// Covers: `story:5-80`, `story:5-81`, `operation:session.on_login`, `error:logged_out`
#[test]
fn scripted_login_recovers_and_failed_login_chains_or_records_when_recovered_by_human_pause() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = AuthSite::start();
    let mut engine = start_engine(&env, &cache);

    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "scripted-login",
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" },
                        "expected_page": { "kind": "text", "text": "Account Dashboard" },
                    },
                    "recovery": {
                        "agent": false,
                        "human_pause": false,
                    }
                }
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    let session_id = engine.ask(2, "run.new_session", &json!({ "run_id": "scripted-login" }))
        ["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));

    // Arm `session.on_login` (stays open until cancelled).
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session.on_login",
        "params": { "session_id": session_id },
    }));

    // Navigate to `/account` -> triggers `session.login` handler request from engine.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": site.url("/account") },
    }));

    let req = loop {
        let message = engine.next().unwrap();
        if message["method"] == "session.login" {
            break message;
        }
    };
    let handler_req_id = req["id"].clone();
    assert_eq!(req["params"]["page_id"], page.page_id.0);

    // Inside `login`, add the valid cookie and reply Ok -> navigation recovers!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "session.add_cookies",
        "params": {
            "session_id": session_id,
            "cookies": [{
                "name": "auth",
                "value": "valid",
                "url": site.url("/"),
            }]
        }
    }));
    let added = loop {
        let message = engine.next().unwrap();
        if message["id"] == 6 {
            break message;
        }
    };
    assert!(
        added["error"].is_null(),
        "add_cookies inside login failed: {added}"
    );

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": handler_req_id,
        "result": {},
    }));

    let nav = loop {
        let message = engine.next().unwrap();
        if message["id"] == 5 {
            break message;
        }
    };
    assert!(
        nav["error"].is_null(),
        "goto after scripted login failed: {nav}"
    );

    // Now clear cookies and make `login` throw an error -> chained in `logged_out.login_error`!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session.clear_cookies",
        "params": { "session_id": session_id },
    }));
    let _ = loop {
        let message = engine.next().unwrap();
        if message["id"] == 7 {
            break message;
        }
    };

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": site.url("/account") },
    }));
    let req2 = loop {
        let message = engine.next().unwrap();
        if message["method"] == "session.login" {
            break message;
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": req2["id"],
        "error": { "code": -32000, "message": "vault credentials expired" },
    }));

    let failed = loop {
        let message = engine.next().unwrap();
        if message["id"] == 8 {
            break message;
        }
    };
    assert_eq!(
        failed["error"]["data"]["code"], "logged_out",
        "expected logged_out: {failed}"
    );
    assert_eq!(
        failed["error"]["data"]["login_error"],
        "vault credentials expired"
    );

    let _ = engine.ask(9, "run.finish", &json!({ "run_id": "scripted-login" }));
    let _ = engine.finish();
}

/// Step 2 (`Reimport`): when a Session was opened from a re-importable source
/// (`state_file`) and its login expires, updating the source file lets Step 2
/// automatically re-import fresh cookies, reload, and recover the navigation
/// (ADR 0006; ticket #747).
///
/// Covers: `story:5-80`, `story:5-81`
#[test]
fn reimport_step_recovers_expired_login_from_refreshed_state_file() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = AuthSite::start();
    let state_path = env.folder().join("storage_state.json");
    let state_json = |value: &str| {
        json!({
            "cookies": [{
                "name": "auth",
                "value": value,
                "domain": "127.0.0.1",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": false,
                "sameSite": "Lax",
            }],
            "origins": [],
        })
    };
    std::fs::write(&state_path, state_json("expired").to_string()).unwrap();

    let mut engine = start_engine(&env, &cache);
    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "reimport-step",
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "source": {
                        "kind": "state_file",
                        "path": state_path.to_string_lossy(),
                    },
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" },
                        "expected_page": { "kind": "text", "text": "Account Dashboard" },
                    },
                    "recovery": {
                        "agent": false,
                        "human_pause": false,
                    }
                }
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    let session_id = engine.ask(2, "run.new_session", &json!({ "run_id": "reimport-step" }))
        ["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));

    // Refresh the state file on disk before hitting `/account`: Step 2 re-imports it!
    std::fs::write(&state_path, state_json("valid").to_string()).unwrap();

    let nav = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("/account") }),
    );
    assert!(
        nav["error"].is_null(),
        "Step 2 re-import must recover expired login: {nav}"
    );

    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "reimport-step" }));
    let _ = engine.finish();

    let provenance = read_provenance(&env, "reimport-step");
    assert!(
        provenance
            .iter()
            .any(|entry| entry["action"] == "login_recovered" && entry["step"] == "reimport"),
        "Provenance must record Step 2 reimport recovery: {provenance:?}"
    );
}

/// When scripted `login` throws an error and Step 5 (`HumanPause`) recovers,
/// the navigation succeeds and Provenance / Run trace record `login_error`
/// alongside `step: "human_pause"` (ADR 0006, ADR 0113; ticket #747).
///
/// Covers: `story:5-80`, `story:5-81`, `operation:session.on_login`, `operation:page.pause_answer`
#[test]
fn scripted_login_exception_recovered_by_human_pause_is_recorded_in_provenance() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = AuthSite::start();
    let mut engine = start_engine_with_surface(&env, &cache, Surface::Cli);

    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "login-err-human-recover",
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" },
                        "expected_page": { "kind": "text", "text": "Account Dashboard" },
                    },
                    "recovery": {
                        "agent": false,
                        "human_pause": true,
                    }
                }
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    let session_id = engine.ask(
        2,
        "run.new_session",
        &json!({ "run_id": "login-err-human-recover" }),
    )["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));

    // Arm `session.on_login`.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session.on_login",
        "params": { "session_id": session_id },
    }));

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": site.url("/account") },
    }));

    // Step 3 (`login`) throws an exception -> ladder falls through to Step 5 Human pause.
    let req = loop {
        let msg = engine.next().unwrap();
        if msg["method"] == "session.login" {
            break msg;
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": req["id"],
        "error": { "code": -32000, "message": "vault credentials expired" },
    }));

    // Wait for Step 5 Human pause to appear in `run.progress`.
    wait_for_pause_in_progress(&mut engine, "login-err-human-recover", 100);

    // Person logs in (sets valid cookie) and answers Done -> navigation recovers!
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "session.add_cookies",
        "params": {
            "session_id": session_id,
            "cookies": [{
                "name": "auth",
                "value": "valid",
                "url": site.url("/"),
            }]
        }
    }));
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == 6 {
            assert!(msg["error"].is_null(), "add_cookies failed: {msg}");
            break;
        }
    }

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "page.pause_answer",
        "params": { "page_id": page.page_id, "answer": "done" },
    }));
    let mut nav = None;
    let mut answered = false;
    while nav.is_none() || !answered {
        let msg = engine.next().unwrap();
        if msg["id"] == 7 {
            assert!(msg["error"].is_null(), "pause_answer failed: {msg}");
            answered = true;
        } else if msg["id"] == 5 {
            nav = Some(msg);
        }
    }
    let nav = nav.unwrap();
    assert!(
        nav["error"].is_null(),
        "Human pause must recover after login exception: {nav}"
    );

    let _ = engine.ask(
        8,
        "run.finish",
        &json!({ "run_id": "login-err-human-recover" }),
    );
    let _ = engine.finish();

    let provenance = read_provenance(&env, "login-err-human-recover");
    assert!(
        provenance.iter().any(|entry| {
            entry["action"] == "login_recovered"
                && entry["step"] == "human_pause"
                && entry["login_error"] == "vault credentials expired"
        }),
        "Provenance must record recovered login_error with step=human_pause: {provenance:?}"
    );
}

/// Closing the page during a recovery-ladder Human pause must propagate
/// `call_cancelled` rather than folding it into `logged_out` (ADR 0113; #747).
///
/// Covers: `story:5-80`, `error:call_cancelled`
#[test]
fn closing_page_during_recovery_human_pause_propagates_call_cancelled() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = AuthSite::start();
    let mut engine = start_engine(&env, &cache);

    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "recovery-cancel",
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" },
                        "expected_page": { "kind": "text", "text": "Account Dashboard" },
                    },
                    "recovery": {
                        "agent": false,
                        "human_pause": true,
                    }
                }
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    let session_id = engine.ask(
        2,
        "run.new_session",
        &json!({ "run_id": "recovery-cancel" }),
    )["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": site.url("/account") },
    }));
    wait_for_pause_in_progress(&mut engine, "recovery-cancel", 100);

    // Close the page while paused -> `page.goto` must fail with `call_cancelled`, NOT `logged_out`.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "page.close",
        "params": { "page_id": page.page_id },
    }));
    let nav = loop {
        let msg = engine.next().unwrap();
        if msg["id"] == 5 {
            break msg;
        }
    };
    assert_eq!(
        nav["error"]["data"]["code"], "call_cancelled",
        "closing page during recovery Human pause must propagate call_cancelled: {nav}"
    );

    let _ = engine.ask(7, "run.finish", &json!({ "run_id": "recovery-cancel" }));
    let _ = engine.finish();
}

/// Clicking a link (unsent navigation) that redirects to `/login` triggers the
/// recovery ladder via `judge_unjudged` / `judge_waited` (ADR 0006; #747).
///
/// Covers: `story:5-80`, `story:5-81`, `operation:page.wait_for_url`
#[test]
fn wait_for_url_triggers_recovery_ladder_on_unsent_navigation_to_login() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = AuthSite::start();
    let mut engine = start_engine(&env, &cache);

    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "unsent-nav-recovery",
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" },
                    },
                    "recovery": {
                        "refresh": { "url": site.url("/auth/refresh"), "method": "POST" },
                        "agent": false,
                        "human_pause": false,
                    }
                }
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    let session_id = engine.ask(
        2,
        "run.new_session",
        &json!({ "run_id": "unsent-nav-recovery" }),
    )["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));

    // Open `/home`, then click `#go-account` which navigates to `/account` -> 302 `/login`.
    let home = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("/home") }),
    );
    assert!(home["error"].is_null(), "goto /home failed: {home}");

    let clicked = engine.ask(
        5,
        "locator.click",
        &json!({ "locator": { "page_id": page.page_id, "selector": "#go-account" } }),
    );
    assert!(clicked["error"].is_null(), "click failed: {clicked}");

    // `page.wait_for_url` matches the redirected `/login` URL and runs `judge_waited` -> recovery ladder -> reloads `/account`!
    let waited = engine.ask(
        6,
        "page.wait_for_url",
        &json!({
            "page_id": page.page_id,
            "url": { "kind": "glob", "pattern": "**/login*" },
        }),
    );
    assert!(
        waited["error"].is_null(),
        "wait_for_url recovery failed: {waited}"
    );

    let title = engine.ask(
        7,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => document.querySelector('h1')?.textContent ?? ''",
        }),
    );
    assert!(
        title["error"].is_null(),
        "evaluate after recovery failed: {title}"
    );
    assert_eq!(
        title["result"]["value"], "Account Dashboard",
        "unsent navigation must recover to Account Dashboard: {title}"
    );

    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "unsent-nav-recovery" }));
    let _ = engine.finish();
}
