//! Real-browser integration tests for HTTP `302` paywall redirects into
//! `tollbit.<domain>` and HTTP `402` demand for payment on Collie's browser
//! page path (ADRs 0045, 0088, 0138; ticket #712):
//! - `page.goto` to a loopback `302 -> tollbit.publisher.test` raises `blocked`
//!   with `payment_required`;
//! - `locator.click` onto a link that triggers an unjudged `302 ->
//!   tollbit.publisher.test` navigation carries its `redirect_chain` onto the
//!   page's next call (`page.wait_for_function` / `page.evaluate`) AND onto
//!   `page.wait_for_url`, raising `blocked` with `payment_required` once;
//! - the Session keeps its cookies and stays open;
//! - with `browser.block_classification: false`, both HTTP `402` and the
//!   `302 -> tollbit.publisher.test` redirect answer their responses without
//!   raising `blocked`.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests bind a local loopback HTTP server on a test thread (ADR 0060)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "real-Chrome test exercises goto, click->evaluate, click->wait_for_url, and cookie persistence on one Session"
)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_test_client::{Attached, Hello};
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, TestEnv, browser_cache};
use serde_json::{Value, json};

use crate::COLLIE;
use crate::page::{BROWSER_DEADLINE, opened};

const PUBLISHER_HOST: &str = "publisher.test";
const TOLLBIT_HOST: &str = "tollbit.publisher.test";

/// Minimal loopback HTTP server serving both `publisher.test` and
/// `tollbit.publisher.test` on one ephemeral port.
struct PaywallSite {
    port: u16,
}

impl PaywallSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                std::thread::spawn(move || serve_paywall(stream, port));
            }
        });
        Self { port }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }
}

fn serve_paywall(mut stream: TcpStream, port: u16) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or("");
    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
    let mut host = String::new();
    let mut has_cookie = false;
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("host:") {
            value.trim().clone_into(&mut host);
        } else if lower.starts_with("cookie:") && lower.contains("sess=kept-712") {
            has_cookie = true;
        }
    }

    if host.starts_with(TOLLBIT_HOST) {
        let body = "<!doctype html><html><head><title>TollBit Gateway</title></head><body><h1>Paywall</h1></body></html>";
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }

    match path {
        "/set-cookie" => {
            let body = "<!doctype html><html><body><p>cookie set</p></body></html>";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: sess=kept-712; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        "/check-cookie" => {
            let marker = if has_cookie { "yes" } else { "no" };
            let body = format!(
                "<!doctype html><html><body><div id=\"cookie\">{marker}</div></body></html>"
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        "/index" => {
            let body = "<!doctype html><html><body>\
                <a id=\"to-paywall\" href=\"/article-redirect\">Read article</a>\
                <a id=\"to-paywall-wait\" href=\"/article-redirect-wait\">Read article 2</a>\
                </body></html>";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        "/article-redirect" | "/article-redirect-wait" => {
            let location = format!("http://{TOLLBIT_HOST}:{port}/articles/1");
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        "/paid-402" => {
            let body = "<!doctype html><html><body><h1>Payment Required</h1></body></html>";
            let _ = write!(
                stream,
                "HTTP/1.1 402 Payment Required\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        _ => {
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    }
}

fn start_engine(env: &TestEnv, cache: &Path, run_id: &str, block_classification: bool) -> Attached {
    let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(BROWSERS_PATH_VARIABLE, cache);
    });
    engine.send(
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .message(),
    );
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": {
                "browser": { "block_classification": block_classification },
                "egress": {
                    "offline": true,
                    "private_ranges": [PUBLISHER_HOST, TOLLBIT_HOST],
                },
                "network": {
                    "resolve": {
                        PUBLISHER_HOST: ["127.0.0.1"],
                        TOLLBIT_HOST: ["127.0.0.1"],
                    },
                },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    engine
}

fn assert_payment_required_redirect(reply: &Value, expected_url: &str, context: &str) {
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("blocked"),
        "{context}: expected blocked: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["cause"],
        json!("payment_required"),
        "{context}: expected payment_required: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["url"],
        json!(expected_url),
        "{context}: expected redirected TollBit URL: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["status"],
        json!(200),
        "{context}: expected final HTTP 200 status: {reply}"
    );
}

/// Real Chromium navigating to a loopback HTTP `302 -> tollbit.publisher.test`
/// paywall redirect raises `blocked` (`payment_required`) on `page.goto`, on an
/// unjudged `locator.click` -> `page.evaluate`, and on `locator.click` ->
/// `page.wait_for_url`, while preserving the Session's cookies and keeping the
/// page open on its Session (#712).
///
/// Covers: story:5-93, error:blocked
#[test]
fn paywall_redirect_raises_payment_required_on_goto_and_click_and_keeps_cookies() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = PaywallSite::start();
    let mut engine = start_engine(&env, &cache, "paywall-redir", true);

    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "paywall-redir" })));
    let expected_tollbit_url = site.url(TOLLBIT_HOST, "/articles/1");

    // 1. Set a Session cookie before meeting the paywall redirect.
    let cookie_set = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/set-cookie") }),
    );
    assert_eq!(
        cookie_set["result"]["response"]["status"],
        json!(200),
        "set-cookie failed: {cookie_set}"
    );

    // 2. Direct `page.goto` to 302 -> `tollbit.publisher.test`.
    let goto_reply = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/article-redirect") }),
    );
    assert_payment_required_redirect(&goto_reply, &expected_tollbit_url, "page.goto 302");

    // 3. Unjudged `locator.click` -> `page.wait_for_function` / `page.evaluate`.
    let indexed = engine.ask(
        5,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/index") }),
    );
    assert_eq!(indexed["result"]["response"]["status"], json!(200));

    let clicked = engine.ask(
        6,
        "locator.click",
        &json!({ "locator": { "page_id": page.page_id, "selector": "#to-paywall" } }),
    );
    assert!(
        clicked.get("result").is_some(),
        "locator.click must answer without waiting for navigation: {clicked}"
    );

    let waited = engine.ask(
        7,
        "page.wait_for_function",
        &json!({
            "page_id": page.page_id,
            "function": "() => location.hostname === 'tollbit.publisher.test' && document.readyState === 'complete'",
        }),
    );
    let next_call = if waited.get("result").is_some() {
        engine.ask(
            8,
            "page.evaluate",
            &json!({ "page_id": page.page_id, "function": "() => document.title" }),
        )
    } else {
        waited
    };
    assert_payment_required_redirect(
        &next_call,
        &expected_tollbit_url,
        "click -> unjudged redirect next call",
    );

    // Raised once: the call after answers normally.
    let title = engine.ask(
        9,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => document.title" }),
    );
    assert_eq!(
        title["result"]["value"],
        json!("TollBit Gateway"),
        "subsequent call should answer once blocked was raised: {title}"
    );

    // 4. `locator.click` -> `page.wait_for_url`.
    let indexed2 = engine.ask(
        10,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/index") }),
    );
    assert_eq!(indexed2["result"]["response"]["status"], json!(200));

    let clicked2 = engine.ask(
        11,
        "locator.click",
        &json!({ "locator": { "page_id": page.page_id, "selector": "#to-paywall-wait" } }),
    );
    assert!(clicked2.get("result").is_some(), "{clicked2}");

    let wait_url = engine.ask(
        12,
        "page.wait_for_url",
        &json!({
            "page_id": page.page_id,
            "url": { "kind": "glob", "pattern": "**/articles/1" },
        }),
    );
    assert_payment_required_redirect(
        &wait_url,
        &expected_tollbit_url,
        "click -> page.wait_for_url",
    );

    // 5. Session cookies survive and the page stays on its original Session.
    let checked = engine.ask(
        13,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/check-cookie") }),
    );
    assert_eq!(checked["result"]["response"]["status"], json!(200));
    let cookie_val = engine.ask(
        14,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => document.getElementById('cookie').textContent",
        }),
    );
    assert_eq!(
        cookie_val["result"]["value"],
        json!("yes"),
        "Session cookie must survive paywall_redirect blocks: {cookie_val}"
    );

    let pages = engine.ask(
        15,
        "session.pages",
        &json!({ "session_id": page.session_id }),
    );
    assert_eq!(pages["result"]["pages"], json!([page.page_id]), "{pages}");

    let _ = engine.ask(16, "run.finish", &json!({ "run_id": "paywall-redir" }));
    let _ = engine.finish();
}

/// With `browser.block_classification: false`, both HTTP `402` and a `302 ->
/// tollbit.publisher.test` paywall redirect answer their responses without
/// raising `blocked` (#712).
///
/// Covers: setting:browser.block_classification
#[test]
fn browser_block_classification_off_skips_402_and_paywall_redirect() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = PaywallSite::start();
    let mut engine = start_engine(&env, &cache, "paywall-off", false);

    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "paywall-off" })));

    let paid = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/paid-402") }),
    );
    assert_eq!(
        paid["result"]["response"]["status"],
        json!(402),
        "block_classification: false must return 402 as served: {paid}"
    );

    let redirected = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(PUBLISHER_HOST, "/article-redirect") }),
    );
    assert_eq!(
        redirected["result"]["response"]["status"],
        json!(200),
        "block_classification: false must return redirected 200 as served: {redirected}"
    );
    assert_eq!(
        redirected["result"]["response"]["url"],
        json!(site.url(TOLLBIT_HOST, "/articles/1")),
        "{redirected}"
    );

    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "paywall-off" }));
    let _ = engine.finish();
}
