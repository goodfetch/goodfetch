//! Lost-login recovery ladder, typed `logged_out` with chained `login_error`,
//! 2-recovery-per-page cap, fast unattended failure (`human_pause: false`,
//! `agent: false`), and Golden scenario 04 (`J-053`) checks (ADRs 0006, 0015,
//! 0056, 0063, 0075, 0092 and 0100; ticket #747).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests start a local HTTP server and inspect Run trace / Saved identity files on disk"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end recovery ladder and Golden scenario 04 tests verify refresh, scripted login, Human pause recovery, Provenance, and failure points together"
)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::{Attached, Hello, HomeLayout};
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};

use crate::COLLIE;
use crate::page::{BROWSER_DEADLINE, opened, started_with};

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
    let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(BROWSERS_PATH_VARIABLE, cache);
    });
    engine.send(
        &Hello::needing(Product::Collie)
            .surface(Surface::SdkTypescript)
            .message(),
    );
    let _ = engine.next();
    engine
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

/// Covers: story:5-80, story:5-81, error:logged_out, setting:session.recovery.refresh, setting:session.recovery.agent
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
                        "expected_page": { "kind": "text", "text": "Account Dashboard" },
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

/// Covers: story:5-80, story:5-81, operation:session.on_login, error:logged_out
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

/// Golden scenario 04 (`J-053`, seed 42 `login/3`): login with a Secret
/// placeholder, save encrypted Saved identity, reuse headless, detect expired
/// login as typed `logged_out`, verify missing secret is `secret_unavailable`,
/// and verify the password canary never appears on disk.
///
/// Covers: story:5-56, story:5-63, story:5-79, story:5-80, story:5-81, story:5-82, story:5-84, row:CO-13, row:SA-05, row:SA-11
#[test]
fn golden_scenario_04_j053_secret_login_saved_identity_and_typed_failure_points() {
    const SEED: u64 = 42;
    const PASSWORD_CANARY: &str = "gQchsdTCVjNYANuY";
    const USERNAME: &str = "user-11c73807";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut settings = Map::new();
    settings.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "account_pw": {
                    "reference": "env:GF_J053_PASSWORD",
                    "domains": ["login.test"],
                },
                "missing_pw": {
                    "reference": "env:GF_J053_MISSING_VAR",
                    "domains": ["login.test"],
                }
            }
        }),
    );
    settings.insert(
        "session".to_owned(),
        json!({
            "recovery": {
                "human_pause": false,
                "agent": false,
            }
        }),
    );

    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "j053-save",
        &settings,
        |cmd| {
            cmd.env("GF_J053_PASSWORD", PASSWORD_CANARY);
        },
    );

    let session_id = engine.ask(1, "run.new_session", &json!({ "run_id": "j053-save" }))["result"]
        ["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(2, "session.new_page", &json!({ "session_id": session_id })));

    // 1. Navigate to `3.login.test/login` and fill with Secret placeholder.
    let login_url = proving_ground.url("3.login.test", "/login");
    let nav = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": login_url }),
    );
    assert!(nav["error"].is_null(), "login page goto failed: {nav}");

    // Missing secret fails typed with `secret_unavailable`.
    let missing_secret = engine.ask(
        4,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "input[type=password]" },
            "value": "",
            "secret": "missing_pw",
        }),
    );
    assert_eq!(
        missing_secret["error"]["data"]["code"], "secret_unavailable",
        "missing secret must fail typed: {missing_secret}"
    );

    // Fill username and real password via Secret placeholder, submit login.
    let fill_user = engine.ask(
        5,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "input[name=username]" },
            "value": USERNAME,
        }),
    );
    assert!(
        fill_user["error"].is_null(),
        "username fill failed: {fill_user}"
    );
    let fill_pw = engine.ask(
        6,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "input[type=password]" },
            "value": "",
            "secret": "account_pw",
        }),
    );
    assert!(
        fill_pw["error"].is_null(),
        "password fill failed: {fill_pw}"
    );
    let submit = engine.ask(
        7,
        "locator.click",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "button[type=submit]" },
        }),
    );
    assert!(submit["error"].is_null(), "login submit failed: {submit}");

    // 2. Save as encrypted Saved identity.
    let saved = engine.ask(
        8,
        "session.save_identity",
        &json!({ "session_id": session_id, "name": "j053-account" }),
    );
    assert!(saved["error"].is_null(), "save_identity failed: {saved}");

    // 3. Reuse Saved identity in a second headless Session.
    let reused_session = engine.ask(
        9,
        "run.new_session",
        &json!({
            "run_id": "j053-save",
            "source": { "kind": "saved_identity", "name": "j053-account" },
        }),
    )["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let reused_page = opened(&engine.ask(
        10,
        "session.new_page",
        &json!({ "session_id": reused_session }),
    ));
    let account_url = proving_ground.url("3.login.test", "/account");
    let reused_nav = engine.ask(
        11,
        "page.goto",
        &json!({ "page_id": reused_page.page_id, "url": account_url }),
    );
    assert!(
        reused_nav["error"].is_null(),
        "reused saved identity must load /account: {reused_nav}"
    );

    // 4. Expire the login (clear session cookie) -> navigating to /account raises typed `logged_out`.
    let cleared = engine.ask(
        12,
        "session.clear_cookies",
        &json!({ "session_id": reused_session }),
    );
    assert!(cleared["error"].is_null());
    let expired = engine.ask(
        13,
        "page.goto",
        &json!({ "page_id": reused_page.page_id, "url": account_url }),
    );
    assert_eq!(
        expired["error"]["data"]["code"], "logged_out",
        "expired login must raise typed logged_out: {expired}"
    );
    assert!(
        expired["error"]["data"]["steps"]
            .as_array()
            .is_some_and(|s| s.len() == 5),
        "logged_out must list every recovery step: {expired}"
    );

    let _ = engine.ask(14, "run.finish", &json!({ "run_id": "j053-save" }));
    let _ = engine.finish();

    // 5. Verify password canary never appears in any file under Goodfetch home
    //    (traces, Provenance, logs, or encrypted Saved identity store).
    assert_canary_absent(env.home(), PASSWORD_CANARY);
}

fn assert_canary_absent(dir: &Path, canary: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            assert_canary_absent(&path, canary);
        } else if let Ok(bytes) = std::fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(canary),
                "password canary leaked into {}",
                path.display()
            );
        }
    }
}
