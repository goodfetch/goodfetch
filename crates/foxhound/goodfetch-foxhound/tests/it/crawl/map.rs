//! Discovery map (`crawl.map`, spec #4753, #4822) integration tests against a
//! controlled loopback HTTP origin with a request-log oracle:
//! - maps 4 candidates including seed (3 eligible, 1 denied) with duplicate
//!   origins preserved and ZERO candidate HEAD/GET/browser probes;
//! - supports `sitemaps_only` mode without fetching seed HTML;
//! - distinguishes `empty`, `unavailable`, `partial` (malformed + failed nested
//!   sitemaps), and `truncated` (independent map limits + bounded omissions);
//! - supports optional deterministic presentation priority, count+byte `after`
//!   pagination with zero extra origin traffic, pre-visit refusal on invalid
//!   inputs, and CLI `foxhound map` / `foxhound crawl map`.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests bind a loopback HTTP origin and write temporary settings files"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests bind a loopback HTTP origin and record received request paths"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use goodfetch_test_support::{TestEnv, cli};
use rstest::rstest;
use serde_json::{Value, json};

use crate::{FOXHOUND, attached};

struct ResponseSpec {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: String,
}

impl ResponseSpec {
    fn ok(content_type: &'static str, body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type,
            body: body.into(),
        }
    }

    fn status(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: body.into(),
        }
    }
}

struct MapOrigin {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl MapOrigin {
    fn start(routes: BTreeMap<String, ResponseSpec>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback map origin");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let routes = Arc::new(routes);

        let stop_loop = Arc::clone(&stop);
        let reqs_loop = Arc::clone(&requests);
        let routes_loop = Arc::clone(&routes);

        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let reqs = Arc::clone(&reqs_loop);
                let routes = Arc::clone(&routes_loop);
                thread::spawn(move || serve_one(&mut stream, &reqs, &routes));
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
        format!("http://{}{path}", self.addr)
    }

    fn recorded(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.requests.lock().unwrap().clear();
    }
}

impl Drop for MapOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn serve_one(
    stream: &mut TcpStream,
    requests: &Mutex<Vec<(String, String)>>,
    routes: &BTreeMap<String, ResponseSpec>,
) {
    let mut buf = [0u8; 4096];
    let Ok(read) = stream.read(&mut buf) else {
        return;
    };
    if read == 0 {
        return;
    }
    let head = String::from_utf8_lossy(&buf[..read]);
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    requests.lock().unwrap().push((method, path.clone()));

    let (status, reason, content_type, body) = match routes.get(&path) {
        Some(spec) => (
            spec.status,
            spec.reason,
            spec.content_type,
            spec.body.as_str(),
        ),
        None => (404, "Not Found", "text/plain; charset=utf-8", "not found"),
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn allow_local_settings() -> Value {
    json!({
        "egress": {
            "allowed_domains": ["127.0.0.1"],
            "private_ranges": ["127.0.0.1"],
        }
    })
}

/// Covers: `operation:crawl.map`
#[test]
fn map_lists_four_candidates_with_zero_candidate_probes_and_supports_sitemaps_only() {
    let mut routes = BTreeMap::new();
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    drop(probe);
    // Start origin first with placeholder; populate absolute URLs using origin.url().
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let _ = addr;

    let origin = MapOrigin::start(BTreeMap::new());
    let base = format!("http://{}", origin.addr);
    drop(origin);

    // Use relative Sitemap/loc paths or build origin with routes that know its port via relative URLs:
    // robots.txt Sitemap uses relative-resolved URL or we spin a tiny origin with dynamic host header?
    // Even simpler: serve /sitemap.xml (discovered cleanly from robots.txt without needing port in body!)
    routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::ok(
            "text/plain; charset=utf-8",
            "User-agent: *\nDisallow: /private/\nSitemap: /sitemap.xml\n",
        ),
    );
    routes.insert(
        "/sitemap.xml".to_owned(),
        ResponseSpec::ok(
            "application/xml; charset=utf-8",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>/public/a</loc></url>
  <url><loc>/private/secret</loc></url>
</urlset>"#,
        ),
    );
    routes.insert(
        "/".to_owned(),
        ResponseSpec::ok(
            "text/html; charset=utf-8",
            r#"<!doctype html><html><body>
  <a href="/public/a">A duplicate</a>
  <a href="/public/b">B only from HTML</a>
</body></html>"#,
        ),
    );
    let _ = base;
    let origin = MapOrigin::start(routes);

    // 1. Default `sitemaps_and_seed` mode: 4 candidates incl. seed (3 eligible, 1 denied).
    let env = TestEnv::new();
    let mut engine = attached(&env);
    let reply = engine.call(
        "map-default",
        "crawl.map",
        &json!({
            "url": origin.url("/"),
            "settings": allow_local_settings(),
        }),
        &mut |_| None,
    );
    assert!(reply.get("error").is_none(), "unexpected error: {reply}");
    let result = &reply["result"];
    assert_eq!(result["status"], json!("complete"), "{result}");
    assert_eq!(result["seed_url"], json!(origin.url("/")));
    assert_eq!(result["final_seed_url"], json!(origin.url("/")));

    let candidates = result["candidates"].as_array().unwrap();
    assert_eq!(
        candidates.len(),
        4,
        "expected 4 candidates incl. seed: {result}"
    );

    let by_url: BTreeMap<&str, &Value> = candidates
        .iter()
        .map(|c| (c["url"].as_str().unwrap(), c))
        .collect();
    assert_eq!(
        by_url[origin.url("/").as_str()]["decision"],
        json!("eligible")
    );
    assert_eq!(
        by_url[origin.url("/public/a").as_str()]["decision"],
        json!("eligible")
    );
    assert_eq!(
        by_url[origin.url("/public/b").as_str()]["decision"],
        json!("eligible")
    );
    assert_eq!(
        by_url[origin.url("/private/secret").as_str()]["decision"],
        json!("denied")
    );
    assert_eq!(
        by_url[origin.url("/private/secret").as_str()]["detail"],
        json!("robots_txt")
    );

    // Duplicate origins preserved for `/public/a` (present in both sitemap and seed HTML).
    let dup_sources = by_url[origin.url("/public/a").as_str()]["sources"]
        .as_array()
        .unwrap();
    let dup_kinds: Vec<&str> = dup_sources
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert_eq!(dup_kinds, vec!["sitemap", "seed_html"]);

    // Origin oracle: ONLY robots.txt, sitemap.xml, and seed `/`; ZERO candidate probes!
    let log = origin.recorded();
    for (method, path) in &log {
        assert_eq!(method, "GET", "non-GET probe observed: {log:?}");
        assert!(
            matches!(path.as_str(), "/robots.txt" | "/sitemap.xml" | "/"),
            "candidate probe leaked to origin: {path} (full log: {log:?})"
        );
    }
    assert!(engine.finished());

    // 2. `sitemaps_only` mode on a fresh engine: skips seed HTML entirely.
    origin.clear();
    let env2 = TestEnv::new();
    let mut engine2 = attached(&env2);
    let reply2 = engine2.call(
        "map-sitemaps-only",
        "crawl.map",
        &json!({
            "url": origin.url("/"),
            "sources": "sitemaps_only",
            "settings": allow_local_settings(),
        }),
        &mut |_| None,
    );
    assert!(reply2.get("error").is_none(), "unexpected error: {reply2}");
    let result2 = &reply2["result"];
    assert_eq!(result2["status"], json!("complete"), "{result2}");
    assert!(result2["final_seed_url"].is_null());
    assert_eq!(result2["candidates"].as_array().unwrap().len(), 2);
    let log2 = origin.recorded();
    assert!(
        !log2.iter().any(|(_, path)| path == "/"),
        "sitemaps_only must not fetch seed HTML: {log2:?}"
    );
    assert!(
        !log2
            .iter()
            .any(|(_, path)| path.starts_with("/public/") || path.starts_with("/private/")),
        "sitemaps_only must not probe candidates: {log2:?}"
    );
    assert!(engine2.finished());
}

/// Covers: `operation:crawl.map`
#[test]
fn map_distinguishes_empty_unavailable_partial_truncated_and_malformed_nested() {
    // 1. `empty`: valid empty sitemap under `sitemaps_only`.
    let mut empty_routes = BTreeMap::new();
    empty_routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::ok("text/plain", "User-agent: *\nSitemap: /empty.xml\n"),
    );
    empty_routes.insert(
        "/empty.xml".to_owned(),
        ResponseSpec::ok(
            "application/xml",
            r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"></urlset>"#,
        ),
    );
    let empty_origin = MapOrigin::start(empty_routes);
    let env = TestEnv::new();
    let mut engine = attached(&env);

    let empty_res = engine.call(
        "empty",
        "crawl.map",
        &json!({
            "url": empty_origin.url("/"),
            "sources": "sitemaps_only",
            "settings": allow_local_settings(),
        }),
        &mut |_| None,
    );
    assert_eq!(empty_res["result"]["status"], json!("empty"), "{empty_res}");
    assert_eq!(empty_res["result"]["candidates"], json!([]));

    // 2. `unavailable`: domain excluded by egress policy -> zero network requests.
    empty_origin.clear();
    let unavail = engine.call(
        "unavail",
        "crawl.map",
        &json!({
            "url": empty_origin.url("/"),
            "settings": { "egress": { "allowed_domains": ["other.example"] } },
        }),
        &mut |_| None,
    );
    assert_eq!(
        unavail["result"]["status"],
        json!("unavailable"),
        "{unavail}"
    );
    assert!(
        empty_origin.recorded().is_empty(),
        "policy-excluded origin must receive zero traffic"
    );

    // 3. `partial`: sitemap index with one valid nested sitemap, one malformed, one 500.
    let mut partial_routes = BTreeMap::new();
    partial_routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::ok("text/plain", "User-agent: *\nSitemap: /index.xml\n"),
    );
    partial_routes.insert(
        "/index.xml".to_owned(),
        ResponseSpec::ok(
            "application/xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>/good.xml</loc></sitemap>
  <sitemap><loc>/malformed.xml</loc></sitemap>
  <sitemap><loc>/broken.xml</loc></sitemap>
</sitemapindex>"#,
        ),
    );
    partial_routes.insert(
        "/good.xml".to_owned(),
        ResponseSpec::ok(
            "application/xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>/article/1</loc></url>
  <url><loc>/article/2</loc></url>
  <url><loc>/article/3</loc></url>
</urlset>"#,
        ),
    );
    partial_routes.insert(
        "/malformed.xml".to_owned(),
        ResponseSpec::ok("application/xml", "<<<not valid xml"),
    );
    partial_routes.insert(
        "/broken.xml".to_owned(),
        ResponseSpec::status(500, "Internal Server Error", "boom"),
    );
    let partial_origin = MapOrigin::start(partial_routes);

    let partial = engine.call(
        "partial",
        "crawl.map",
        &json!({
            "url": partial_origin.url("/"),
            "sources": "sitemaps_only",
            "settings": allow_local_settings(),
        }),
        &mut |_| None,
    );
    assert_eq!(partial["result"]["status"], json!("partial"), "{partial}");
    let outcomes: Vec<&str> = partial["result"]["sources_read"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["outcome"].as_str().unwrap())
        .collect();
    assert!(outcomes.contains(&"read"), "{outcomes:?}");
    assert!(outcomes.contains(&"malformed"), "{outcomes:?}");
    assert!(outcomes.contains(&"failed"), "{outcomes:?}");

    // 4. `truncated`: `max_candidates: 2` caps the 3 entries from `/good.xml`.
    let truncated = engine.call(
        "truncated",
        "crawl.map",
        &json!({
            "url": partial_origin.url("/"),
            "sources": "sitemaps_only",
            "map_limits": { "max_candidates": 2 },
            "settings": allow_local_settings(),
        }),
        &mut |_| None,
    );
    assert_eq!(
        truncated["result"]["status"],
        json!("truncated"),
        "{truncated}"
    );
    assert_eq!(
        truncated["result"]["candidates"].as_array().unwrap().len(),
        2
    );
    assert!(
        truncated["result"]["omissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["kind"] == "max_candidates" && o["count"] == 1),
        "{truncated}"
    );
    assert!(engine.finished());
}

/// Pre-visit validation rejects malformed URLs, zero limits, zero timeouts,
/// and invalid cursors with exact error codes and zero network traffic.
///
/// Covers: `operation:crawl.map`
#[rstest]
#[case::bad_url("bad-url", Some("not-a-url"), json!({}), "invalid_params")]
#[case::zero_limit("zero-limit", None, json!({ "limit": 0 }), "invalid_params")]
#[case::zero_bytes("zero-bytes", None, json!({ "max_bytes": 0 }), "invalid_params")]
#[case::zero_timeout("zero-timeout", None, json!({ "timeout": 0 }), "setting_invalid")]
#[case::bad_cursor("bad-cursor", None, json!({ "after": "invalid" }), "invalid_params")]
fn map_pre_visit_refusals_reject_invalid_inputs_without_network_traffic(
    #[case] id: &str,
    #[case] explicit_url: Option<&str>,
    #[case] extra_params: Value,
    #[case] expected_code: &str,
) {
    let origin = MapOrigin::start(BTreeMap::new());
    let env = TestEnv::new();
    let mut engine = attached(&env);

    let mut params = extra_params
        .as_object()
        .cloned()
        .expect("extra params object");
    params.insert(
        "url".to_owned(),
        json!(explicit_url.map_or_else(|| origin.url("/"), str::to_owned)),
    );

    let reply = engine.call(id, "crawl.map", &Value::Object(params), &mut |_| None);
    assert_eq!(
        reply["error"]["data"]["code"],
        json!(expected_code),
        "{id} should fail with {expected_code}: {reply}"
    );
    assert!(
        origin.recorded().is_empty(),
        "pre-visit refusal `{id}` must send zero HTTP requests"
    );
    assert!(engine.finished());
}

/// Covers: `operation:crawl.map`, `command:crawl.map`, `command:map`
#[test]
fn map_paginates_with_priority_bare_origin_and_supports_cli() {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        ResponseSpec::ok("text/plain", "User-agent: *\nSitemap: /sitemap.xml\n"),
    );
    routes.insert(
        "/sitemap.xml".to_owned(),
        ResponseSpec::ok(
            "application/xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>/blog/1</loc></url>
  <url><loc>/docs/guide</loc></url>
  <url><loc>/blog/2</loc></url>
</urlset>"#,
        ),
    );
    let origin = MapOrigin::start(routes);
    // Bare origin without trailing `/` exercises `serve_page` seed URL normalization.
    let bare_origin = format!("http://{}", origin.addr);

    let env = TestEnv::new();
    let mut engine = attached(&env);

    // Priority + count pagination: `/docs/guide` boosted to index 0; page 2 makes zero origin requests.
    let page1 = engine.call(
        "p1",
        "crawl.map",
        &json!({
            "url": bare_origin,
            "sources": "sitemaps_only",
            "priority": { "rules": [{ "pattern": "**/docs/*", "priority": 10 }] },
            "limit": 2,
            "settings": allow_local_settings(),
        }),
        &mut |_| None,
    );
    assert!(page1.get("error").is_none(), "{page1}");
    let c1 = page1["result"]["candidates"].as_array().unwrap();
    assert_eq!(c1.len(), 2);
    assert_eq!(c1[0]["url"], json!(origin.url("/docs/guide")));
    assert_eq!(c1[0]["priority_score"], json!(10));
    assert_eq!(c1[0]["order"], json!(0));
    assert_eq!(c1[1]["order"], json!(1));
    let cursor = page1["result"]["next"].as_str().expect("next cursor");

    origin.clear();
    let page2 = engine.call(
        "p2",
        "crawl.map",
        &json!({
            "url": bare_origin,
            "after": cursor,
            "limit": 2,
        }),
        &mut |_| None,
    );
    assert!(page2.get("error").is_none(), "{page2}");
    let c2 = page2["result"]["candidates"].as_array().unwrap();
    assert_eq!(c2.len(), 1);
    assert_eq!(c2[0]["order"], json!(2));
    assert!(page2["result"]["next"].is_null());
    assert!(
        origin.recorded().is_empty(),
        "paginated continuation must send zero origin requests"
    );
    assert!(engine.finished());

    // CLI `foxhound map <url> --sources sitemaps_only --json` and
    // `foxhound crawl map <url> --sources sitemaps_only --json`.
    let settings_file = env.home().join("map-settings.json");
    std::fs::write(&settings_file, allow_local_settings().to_string()).unwrap();
    let settings_arg = settings_file.to_str().unwrap();
    let target_url = origin.url("/");
    let assert_map_cli = |command_prefix: &[&str]| {
        let output = cli(&env, FOXHOUND)
            .args(command_prefix)
            .args([
                &target_url,
                "--sources",
                "sitemaps_only",
                "--settings",
                settings_arg,
                "--json",
            ])
            .run()
            .expect("run foxhound map");
        assert_eq!(
            output.exit,
            Some(0),
            "map CLI ({command_prefix:?}) failed: {output:?}"
        );
        let parsed: Value = serde_json::from_str(output.stdout.trim()).expect("valid json output");
        assert_eq!(parsed["status"], json!("complete"));
        assert_eq!(parsed["candidates"].as_array().unwrap().len(), 3);
    };
    assert_map_cli(&["map"]);
    assert_map_cli(&["crawl", "map"]);
}
