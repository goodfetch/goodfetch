//! Direct read (`crawl.read`, spec #4753, #4816) integration tests against a
//! controlled loopback HTTP origin with a request-log oracle:
//! - follows policy-permitted redirects, returns requested `links` and served
//!   XPath fields with zero visits to extracted links, and indexes `pages` for
//!   `dataset.search` by default;
//! - refuses `dataset.records: false`, top-level `#`-prefixed fields, invalid
//!   XPath syntax, and non-node-result XPath expressions before any network
//!   traffic reaches the origin;
//! - preserves handled `404` Records, never fabricates content on terminal
//!   `429`, does not escalate on absent main content, allows embedded `#`
//!   field names, and keeps `dataset.query` SQL-readable when
//!   `dataset.search.index: false`;
//! - verifies `foxhound read` and `foxhound crawl read` CLI stdout Markdown
//!   matches `CrawlReadResult::markdown` byte-for-byte for absent, repeated,
//!   and distinct document titles.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests bind a loopback HTTP origin and write temporary settings files"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests bind a loopback HTTP origin and record received request paths"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use goodfetch_test_support::{TestEnv, cli};
use serde_json::{Value, json};

use crate::{FOXHOUND, attached};

struct ResponseSpec {
    status: u16,
    reason: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl ResponseSpec {
    fn html(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
            body: body.into(),
        }
    }

    fn text(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type", "text/plain; charset=utf-8".to_owned())],
            body: body.into(),
        }
    }

    fn redirect(location: impl Into<String>) -> Self {
        Self {
            status: 302,
            reason: "Found",
            headers: vec![("Location", location.into())],
            body: String::new(),
        }
    }
}

/// Loopback HTTP/1.1 origin recording every request path it receives.
struct OriginOracle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl OriginOracle {
    fn start(routes: BTreeMap<String, ResponseSpec>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback origin");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let routes = Arc::new(routes);

        let stop_loop = Arc::clone(&stop);
        let reqs_loop = Arc::clone(&requests);
        let routes_loop = Arc::clone(&routes);

        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let Some(path) = read_request_path(&mut stream) else {
                    continue;
                };
                reqs_loop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(path.clone());
                let fallback = ResponseSpec::text(404, "Not Found", "not found");
                let spec = routes_loop.get(&path).unwrap_or(&fallback);
                let mut wire = format!("HTTP/1.1 {} {}\r\n", spec.status, spec.reason);
                for (name, value) in &spec.headers {
                    let _ = write!(wire, "{name}: {value}\r\n");
                }
                let _ = write!(
                    wire,
                    "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    spec.body.len(),
                    spec.body
                );
                let _ = stream.write_all(wire.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr,
            stop,
            requests,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for OriginOracle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_request_path(stream: &mut TcpStream) -> Option<String> {
    let mut buf = [0_u8; 4096];
    let mut raw = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() >= 16_384 {
                    break;
                }
            }
        }
    }
    let head = String::from_utf8_lossy(&raw);
    let first_line = head.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    Some(target.to_owned())
}

fn loopback_settings(extra: &Value) -> Value {
    let mut base = json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
    });
    if let (Some(base_obj), Some(extra_obj)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            base_obj.insert(k.clone(), v.clone());
        }
    }
    base
}

/// Permitted redirect + requested `links` + served XPath field returns
/// separate `title`/`source_url`/`final_url`/`status`/`run_id` and visits ZERO
/// extracted links; default `pages` Record is searchable via `dataset.search`.
///
/// Covers: `operation:crawl.read`
#[test]
fn direct_read_follows_redirect_returns_links_and_xpath_without_visiting_links() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::text(200, "OK", "User-agent: *\nAllow: /\n"),
    );
    routes.insert("/redirect".to_owned(), ResponseSpec::redirect("/article"));
    routes.insert(
        "/article".to_owned(),
        ResponseSpec::html(
            200,
            "OK",
            concat!(
                "<!doctype html><html><head>",
                "<title>Distinct Browser Tab Title</title>",
                "<meta name=\"author\" content=\"Ada Lovelace\">",
                "</head><body><main><article>",
                "<h1>Engine Notes</h1>",
                "<p>Analytical engine direct read body with ",
                "<a href=\"/linked-1\">Link One</a> and ",
                "<a href=\"/linked-2\">Link Two</a>.</p>",
                "</article></main></body></html>"
            ),
        ),
    );
    let origin = OriginOracle::start(routes);
    let mut engine = attached(&env);

    let reply = engine.call(
        "read-1",
        "crawl.read",
        &json!({
            "run_id": "direct-read-1",
            "url": origin.url("/redirect"),
            "formats": { "markdown": true, "links": true },
            "fields": {
                "author": {
                    "locator": { "kind": "xpath", "selector": "//meta[@name='author']" },
                    "attribute": "content",
                }
            },
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("direct read must not dispatch handler requests: {handle}"),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert_eq!(result["run_id"], json!("direct-read-1"));
    assert_eq!(result["source_url"], json!(origin.url("/redirect")));
    assert_eq!(result["final_url"], json!(origin.url("/article")));
    assert_eq!(result["status"], json!(200));
    assert_eq!(result["title"], json!("Distinct Browser Tab Title"));
    let markdown = result["markdown"].as_str().expect("markdown returned");
    assert!(
        markdown.contains("Analytical engine direct read body"),
        "{markdown}"
    );
    assert!(
        !markdown.contains("Distinct Browser Tab Title"),
        "title must remain separate from raw markdown: {markdown}"
    );
    assert_eq!(result["fields"]["author"], json!("Ada Lovelace"));
    let links = result["links"].as_array().expect("links returned");
    assert!(
        links
            .iter()
            .any(|l| l["href"].as_str().is_some_and(|h| h.ends_with("/linked-1")))
            && links
                .iter()
                .any(|l| l["href"].as_str().is_some_and(|h| h.ends_with("/linked-2"))),
        "expected both links in result: {links:?}"
    );

    // Request-log oracle: ZERO extracted links were visited.
    let seen = origin.requests();
    assert!(
        !seen.iter().any(|p| p == "/linked-1" || p == "/linked-2"),
        "direct read must never visit extracted links; saw: {seen:?}"
    );
    assert!(
        seen.iter().any(|p| p == "/redirect") && seen.iter().any(|p| p == "/article"),
        "expected redirect and final article requests; saw: {seen:?}"
    );

    // Default `pages` Record is searchable via `dataset.search`.
    let search = engine.call(
        "search-1",
        "dataset.search",
        &json!({
            "run_id": "direct-read-1",
            "dataset": "pages",
            "text": "Analytical",
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(search.get("error").is_none(), "{search}");
    let hits = search["result"]["records"].as_array().expect("search hits");
    assert_eq!(hits.len(), 1, "{search}");
    assert_eq!(hits[0]["value"]["url"], json!(origin.url("/article")));
}

/// Pre-visit validation refuses `dataset.records: false`, top-level `#` field
/// names, invalid XPath syntax, and non-node-result XPath expressions with
/// ZERO network requests reaching the origin.
///
/// Covers: `operation:crawl.read`
#[test]
fn direct_read_refuses_invalid_config_pre_visit_with_zero_network_traffic() {
    let env = TestEnv::new();
    let origin = OriginOracle::start(BTreeMap::new());
    let mut engine = attached(&env);

    // 1. dataset.records: false
    let records_off = engine.call(
        "refuse-records-off",
        "crawl.read",
        &json!({
            "url": origin.url("/never"),
            "settings": loopback_settings(&json!({ "dataset": { "records": false } })),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        records_off["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{records_off}"
    );

    // 2. top-level reserved `#` field name
    let reserved_field = engine.call(
        "refuse-hash-field",
        "crawl.read",
        &json!({
            "url": origin.url("/never"),
            "fields": {
                "#secret": { "locator": { "kind": "css", "selector": "h1" } }
            },
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        reserved_field["error"]["data"]["code"],
        json!("invalid_params"),
        "{reserved_field}"
    );

    // 3. invalid XPath syntax
    let bad_xpath = engine.call(
        "refuse-bad-xpath",
        "crawl.read",
        &json!({
            "url": origin.url("/never"),
            "fields": {
                "broken": { "locator": { "kind": "xpath", "selector": "//[[[" } }
            },
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        bad_xpath["error"]["data"]["code"],
        json!("invalid_params"),
        "{bad_xpath}"
    );

    // 4. non-node-result XPath expression
    let scalar_xpath = engine.call(
        "refuse-scalar-xpath",
        "crawl.read",
        &json!({
            "url": origin.url("/never"),
            "fields": {
                "n": { "locator": { "kind": "xpath", "selector": "count(//a)" } }
            },
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        scalar_xpath["error"]["data"]["code"],
        json!("invalid_params"),
        "{scalar_xpath}"
    );

    // ZERO network requests may have reached the origin.
    assert!(
        origin.requests().is_empty(),
        "pre-visit refusals must send zero network traffic; saw: {:?}",
        origin.requests()
    );
}

/// Handled `404` yields a Record, terminal `429` never fabricates content,
/// absent main content does not escalate, embedded `#` field names are
/// permitted, and `dataset.search.index: false` keeps Records SQL-queryable.
///
/// Covers: `operation:crawl.read`
#[test]
fn direct_read_404_429_empty_main_content_embedded_hash_and_sql_query() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::text(200, "OK", "User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/missing".to_owned(),
        ResponseSpec::html(
            404,
            "Not Found",
            "<html><head><title>Missing Page</title></head><body><main><h1>Missing</h1><p>Custom 404 body.</p></main></body></html>",
        ),
    );
    routes.insert(
        "/throttled".to_owned(),
        ResponseSpec::text(429, "Too Many Requests", "slow down"),
    );
    routes.insert(
        "/empty".to_owned(),
        ResponseSpec::html(
            200,
            "OK",
            "<html><head><title>Empty</title></head><body></body></html>",
        ),
    );
    routes.insert(
        "/sql-only".to_owned(),
        ResponseSpec::html(
            200,
            "OK",
            "<html><head><title>SQL Page</title></head><body><main><h1 class=\"tag\">Embedded</h1><p>Queryable body.</p></main></body></html>",
        ),
    );
    let origin = OriginOracle::start(routes);
    let mut engine = attached(&env);

    // Handled 404 keeps Record
    let r404 = engine.call(
        "read-404",
        "crawl.read",
        &json!({
            "run_id": "read-404",
            "url": origin.url("/missing"),
            "settings": loopback_settings(&json!({ "crawl": { "handle_statuses": [404] } })),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(r404.get("error").is_none(), "{r404}");
    assert_eq!(r404["result"]["status"], json!(404));
    assert!(
        r404["result"]["markdown"]
            .as_str()
            .is_some_and(|m| m.contains("Custom 404 body")),
        "{r404}"
    );

    // Terminal 429 never fabricates content
    let r429 = engine.call(
        "read-429",
        "crawl.read",
        &json!({
            "run_id": "read-429",
            "url": origin.url("/throttled"),
            "settings": loopback_settings(&json!({ "crawl": { "retry": { "max": 0 } } })),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(r429.get("error").is_none(), "{r429}");
    assert!(
        r429["result"].get("markdown").is_none() || r429["result"]["markdown"].is_null(),
        "terminal 429 must never fabricate markdown: {r429}"
    );
    assert_ne!(
        r429["result"]["outcome"]["kind"],
        json!("succeeded"),
        "{r429}"
    );

    // Missing main content never triggers browser escalation (runs cleanly on HTTP tier)
    let rempty = engine.call(
        "read-empty",
        "crawl.read",
        &json!({
            "run_id": "read-empty",
            "url": origin.url("/empty"),
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(rempty.get("error").is_none(), "{rempty}");
    assert_eq!(rempty["result"]["status"], json!(200));
    assert_eq!(rempty["result"]["main_content"], json!("none"));

    // Embedded `#` field name allowed + `dataset.search.index: false` keeps SQL `dataset.query` working
    let rsql = engine.call(
        "read-sql",
        "crawl.read",
        &json!({
            "run_id": "read-sql",
            "url": origin.url("/sql-only"),
            "fields": {
                "a#b": { "locator": { "kind": "css", "selector": "h1.tag" } }
            },
            "settings": loopback_settings(&json!({ "dataset": { "search": { "index": false } } })),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(rsql.get("error").is_none(), "{rsql}");
    assert_eq!(rsql["result"]["fields"]["a#b"], json!("Embedded"));

    let query = engine.call(
        "query-sql",
        "dataset.query",
        &json!({
            "runs": ["read-sql"],
            "sql": "SELECT url, CAST(value->>'status' AS INTEGER) FROM records('read-sql')",
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(query.get("error").is_none(), "{query}");
    let rows = query["result"]["rows"].as_array().expect("sql rows");
    assert_eq!(rows.len(), 1, "{query}");
    assert_eq!(rows[0][0], json!(origin.url("/sql-only")));
    assert_eq!(rows[0][1], json!(200));
}

/// CLI `foxhound read` and `foxhound crawl read` print raw Markdown matching
/// extraction byte-for-byte for absent, repeated, and distinct titles.
///
/// Covers: `command:read`, `command:crawl.read`, `operation:crawl.read`
#[test]
fn cli_read_and_crawl_read_emit_exact_unmodified_markdown_bytes() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::text(200, "OK", "User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/absent-title".to_owned(),
        ResponseSpec::html(
            200,
            "OK",
            "<html><body><main><article><h1>Untitled Story</h1><p>No head title tag here.</p></article></main></body></html>",
        ),
    );
    routes.insert(
        "/repeated-title".to_owned(),
        ResponseSpec::html(
            200,
            "OK",
            "<html><head><title>Repeated Heading</title></head><body><main><article><h1>Repeated Heading</h1><p>Heading matches title.</p></article></main></body></html>",
        ),
    );
    routes.insert(
        "/distinct-title".to_owned(),
        ResponseSpec::html(
            200,
            "OK",
            "<html><head><title>Tab Only Title</title></head><body><main><article><h1>Article Headline</h1><p>Distinct heading and title.</p></article></main></body></html>",
        ),
    );
    let origin = OriginOracle::start(routes);

    let settings_path = env.folder().join("read-settings.json");
    std::fs::write(&settings_path, loopback_settings(&json!({})).to_string()).unwrap();
    let settings_arg = settings_path.to_str().unwrap();

    for (path, expected_title) in [
        ("/absent-title", None),
        ("/repeated-title", Some("Repeated Heading")),
        ("/distinct-title", Some("Tab Only Title")),
    ] {
        let url = origin.url(path);

        let as_json = cli(&env, FOXHOUND)
            .args(["read", &url, "--settings", settings_arg, "--json"])
            .run()
            .unwrap();
        assert_eq!(
            as_json.exit,
            Some(0),
            "json read failed for {path}: {as_json:?}"
        );
        let parsed: Value = serde_json::from_str(as_json.stdout.trim()).unwrap();
        assert_eq!(parsed["title"].as_str(), expected_title, "{parsed}");
        let expected_markdown = parsed["markdown"]
            .as_str()
            .expect("markdown present in json result");

        let standalone = cli(&env, FOXHOUND)
            .args(["read", &url, "--settings", settings_arg])
            .run()
            .unwrap();
        assert_eq!(
            standalone.exit,
            Some(0),
            "read failed for {path}: {standalone:?}"
        );
        assert_eq!(
            standalone.stdout.as_bytes(),
            expected_markdown.as_bytes(),
            "`foxhound read` stdout must match markdown byte-for-byte for {path}"
        );

        let subcommand = cli(&env, FOXHOUND)
            .args(["crawl", "read", &url, "--settings", settings_arg])
            .run()
            .unwrap();
        assert_eq!(
            subcommand.exit,
            Some(0),
            "crawl read failed for {path}: {subcommand:?}"
        );
        assert_eq!(
            subcommand.stdout.as_bytes(),
            expected_markdown.as_bytes(),
            "`foxhound crawl read` stdout must match markdown byte-for-byte for {path}"
        );
    }
}
