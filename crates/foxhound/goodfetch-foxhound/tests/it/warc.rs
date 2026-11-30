//! WARC 1.1 crawl output, replay, rollover, storage stops and secret-canary
//! cases (spec #582, #1031; ADRs 0067, 0105 and 0122), on Foxhound's
//! executable over stdio.
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test reading temporary WARC files and serving a local loopback socket"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test serving an in-process loopback HTTP stand-in socket"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
#[cfg(target_os = "linux")]
use std::net::SocketAddr;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bytes::Bytes;
use goodfetch_engine::warc::{self, RecordType};
#[cfg(target_os = "linux")]
use goodfetch_protocol::catalog::Product;
#[cfg(target_os = "linux")]
use goodfetch_protocol::home::DaemonFile;
use goodfetch_test_client::{Attached, HomeLayout};
#[cfg(target_os = "linux")]
use goodfetch_test_client::{DaemonClient, Hello};
#[cfg(not(windows))]
use goodfetch_test_support::browser_cache_with_lightpanda;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, Output, ProvingGround, SecretKind, TestEnv, browser_cache,
};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{
    Foreground, MESSAGE_DEADLINE, StorageMetrics, fill_filesystem, free_filesystem, inside_mount,
    ops_get, tmpfs_mounted, tmpfs_mounted_home, wait_storage_metrics_at,
};
use rstest::rstest;
use serde_json::{Value, json};

use crate::fetch_tiers::tiers;
use crate::frontier::seed_labels;
use crate::{FOXHOUND, attached, attached_with};

/// Encodes `warc.folder = <path>` as a Windows-safe TOML basic string.
fn warc_folder_toml(dir: &Path) -> String {
    let encoded =
        serde_json::to_string(&dir.to_string_lossy()).expect("path encodes as TOML string");
    format!("warc.folder = {encoded}\n")
}

/// Asserts that `report` ran in replay mode with zero recording misses
/// (`RecordingReport::misses` uses `skip_serializing_if = "Vec::is_empty"`).
fn assert_no_recording_misses(report: &Value, context: &str) {
    let recording = &report["result"]["recording"];
    assert_eq!(recording["mode"], "replay", "{context}: {report}");
    let misses = recording.get("misses");
    assert!(
        misses.is_none() || misses.and_then(Value::as_array).is_some_and(Vec::is_empty),
        "{context}: WARC replay must have zero misses; got {misses:?} in {report}"
    );
}

fn seed(url: &str) -> Value {
    json!({ "url": url, "label": "page" })
}

/// A minimal in-process HTTP/1.1 loopback server serving fixed routes so
/// offline replay tests can drop the server completely before replaying.
struct LocalHttpSite {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[derive(Clone)]
struct Route {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Route {
    fn html(body: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "text/html; charset=utf-8".to_owned(),
            )],
            body: body.as_bytes().to_vec(),
        }
    }

    fn text(body: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "text/plain; charset=utf-8".to_owned(),
            )],
            body: body.as_bytes().to_vec(),
        }
    }

    fn redirect(location: &str) -> Self {
        Self {
            status: 302,
            reason: "Found",
            headers: vec![("Location".to_owned(), location.to_owned())],
            body: Vec::new(),
        }
    }
}

impl LocalHttpSite {
    fn start(routes: BTreeMap<String, Route>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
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
                let route = routes.get(path).cloned().unwrap_or_else(|| Route {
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
                for (k, v) in &route.headers {
                    let _ = write!(response, "{k}: {v}\r\n");
                }
                response.push_str("\r\n");
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&route.body);
                let _ = stream.flush();
            }
        });
        Self {
            addr: format!("127.0.0.1:{}", addr.port()),
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://warc.test:{}{path}", self.port())
    }

    fn port(&self) -> &str {
        self.addr.split(':').nth(1).unwrap()
    }

    fn resolve_map() -> Value {
        json!({ "warc.test": ["127.0.0.1"] })
    }
}

impl Drop for LocalHttpSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn crawl_settings(resolve: &Value, extra: &Value) -> Value {
    let mut base = json!({
        "fetch": { "tier": "http" },
        "network": { "resolve": resolve },
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "politeness": { "domain": { "delay": 0 } },
    });
    merge_json(&mut base, extra);
    base
}

fn merge_json(target: &mut Value, patch: &Value) {
    if let (Some(t), Some(p)) = (target.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            if let Some(existing) = t.get_mut(k) {
                merge_json(existing, v);
            } else {
                t.insert(k.clone(), v.clone());
            }
        }
    } else {
        *target = patch.clone();
    }
}

fn run_code_free(
    engine: &mut Attached,
    run_id: &str,
    seeds: &[Value],
    settings: &Value,
    recording: Option<&Value>,
) -> (Value, Vec<Value>) {
    let mut params = json!({
        "run_id": run_id,
        "seeds": seeds,
        "labels": seed_labels(seeds),
        "datasets": [],
        "extraction": {
            "formats": { "markdown": true },
            "follow": "scope",
        },
        "settings": settings,
    });
    if let Some(rec) = recording {
        params["recording"] = rec.clone();
    }
    let started = engine.call("start", "crawl.start", &params, &mut |handle| {
        panic!("code-free crawl sent unexpected handler request: {handle}");
    });
    if started.get("error").is_some() {
        return (started, Vec::new());
    }
    let report = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let records = read_records(engine, run_id);
    (report, records)
}

fn read_records(engine: &mut Attached, run_id: &str) -> Vec<Value> {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "records", "method": "run.records",
        "params": { "run_id": run_id, "dataset": "pages" },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "records", "credits": 1000 },
    }));
    let mut records = Vec::new();
    loop {
        let message = engine
            .next()
            .expect("engine closed before run.records ended");
        if message["method"] == "$/record" {
            records.push(message["params"]["record"]["value"].clone());
        } else if message.get("id") == Some(&json!("records")) {
            break;
        }
    }
    records
}

fn warc_files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                Path::new(n)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("warc"))
                    || n.to_ascii_lowercase().ends_with(".warc.gz")
            })
        })
        .collect();
    files.sort();
    files
}

fn canonical_pages(records: &[Value]) -> BTreeMap<String, String> {
    records
        .iter()
        .map(|r| {
            (
                r["url"].as_str().unwrap_or_default().to_owned(),
                r["markdown"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// An HTTP crawl with `warc.enabled = true` writes WARC 1.1 files that a
/// Response recording replays offline (with no live server) to the exact same
/// Records.
///
/// Covers: story:6-303, setting:warc.enabled, setting:warc.compression,
/// setting:warc.folder, operation:crawl.start, operation:run.records
#[rstest]
#[case::gzip("gzip", ".warc.gz")]
#[case::plain("none", ".warc")]
fn http_crawl_writes_warc_1_1_that_replays_to_the_same_records(
    #[case] compression: &str,
    #[case] expected_ext: &str,
) {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-out");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/".to_owned(),
        Route::html(
            "<!doctype html><html><body><h1>Home</h1><a href=\"/a\">A</a><a href=\"/b\">B</a></body></html>",
        ),
    );
    routes.insert(
        "/a".to_owned(),
        Route::html(
            "<!doctype html><html><body><h1>Page Alpha</h1><p>Alpha content.</p></body></html>",
        ),
    );
    routes.insert(
        "/b".to_owned(),
        Route::html(
            "<!doctype html><html><body><h1>Page Beta</h1><p>Beta content.</p></body></html>",
        ),
    );
    let site = LocalHttpSite::start(routes);
    let seed_url = site.url("/");
    let resolve = LocalHttpSite::resolve_map();

    let mut engine = attached(&env);
    let settings = crawl_settings(
        &resolve,
        &json!({
            "warc": {
                "enabled": true,
                "compression": compression,
            }
        }),
    );
    let (report, live_records) = run_code_free(
        &mut engine,
        "warc-live",
        &[seed(&seed_url)],
        &settings,
        None,
    );
    assert_eq!(
        report["result"]["lifecycle"], "finished",
        "live report: {report}"
    );
    assert_eq!(live_records.len(), 3, "expected 3 live pages");

    let files = warc_files_in(&warc_dir);
    assert_eq!(files.len(), 1, "expected 1 WARC file in {warc_dir:?}");
    let warc_path = &files[0];
    assert!(
        warc_path.to_str().unwrap().ends_with(expected_ext),
        "expected extension {expected_ext}, got {warc_path:?}"
    );
    let raw = Bytes::from(std::fs::read(warc_path).unwrap());
    let parsed = warc::read(&raw, 100).expect("written WARC must parse as valid WARC 1.1");
    assert_eq!(parsed[0].record_type(), RecordType::Warcinfo);
    assert!(
        parsed
            .iter()
            .any(|r| r.record_type() == RecordType::Response),
        "WARC must contain response records"
    );

    // Drop the live HTTP server completely: replay must succeed offline.
    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
        "warc": { "enabled": false },
    });
    let recording = json!({
        "mode": "replay",
        "path": warc_path.display().to_string(),
    });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-replay",
        &[seed(&seed_url)],
        &replay_settings,
        Some(&recording),
    );
    let _ = engine.finish();
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "replay report: {replay_report}"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed crawl must produce the exact same Records as the live crawl"
    );
}

/// `warc.content: documents` archives only each crawl request's document and
/// redirect hops (excluding `robots.txt`), whereas `warc.content: all`
/// includes `robots.txt` as well.
///
/// Covers: setting:warc.content, setting:warc.enabled, operation:crawl.start
#[test]
fn warc_content_documents_holds_only_documents_and_redirect_hops() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert("/old".to_owned(), Route::redirect("/new"));
    routes.insert(
        "/new".to_owned(),
        Route::html("<!doctype html><html><body><h1>Redirected Target</h1></body></html>"),
    );
    let site = LocalHttpSite::start(routes);
    let seed_url = site.url("/old");
    let resolve = LocalHttpSite::resolve_map();

    let mut engine = attached(&env);

    // 1. warc.content = "documents"
    let docs_settings = crawl_settings(
        &resolve,
        &json!({
            "warc": { "enabled": true, "content": "documents" },
            "site_preferences": { "respect_robots_txt": true },
        }),
    );
    let (docs_report, _) = run_code_free(
        &mut engine,
        "warc-docs-only",
        &[seed(&seed_url)],
        &docs_settings,
        None,
    );
    assert_eq!(docs_report["result"]["lifecycle"], "finished");
    let docs_dir = HomeLayout::of(env.home())
        .run_folder("warc-docs-only")
        .join("warc");
    let docs_files = warc_files_in(&docs_dir);
    assert_eq!(docs_files.len(), 1);
    let docs_records = warc::read(&Bytes::from(std::fs::read(&docs_files[0]).unwrap()), 100)
        .expect("documents WARC parses");
    let docs_uris: Vec<&str> = docs_records
        .iter()
        .filter(|r| r.record_type() == RecordType::Response)
        .filter_map(warc::Record::target_uri)
        .collect();
    assert!(
        docs_uris.iter().any(|u| u.ends_with("/old")),
        "redirect hop /old must be present: {docs_uris:?}"
    );
    assert!(
        docs_uris.iter().any(|u| u.ends_with("/new")),
        "target document /new must be present: {docs_uris:?}"
    );
    assert!(
        !docs_uris.iter().any(|u| u.ends_with("/robots.txt")),
        "robots.txt must NOT be present in documents mode: {docs_uris:?}"
    );

    let _ = engine.finish();

    // 2. warc.content = "all" (fresh TestEnv so robots.txt is fetched rather
    // than reused from the shared Politeness file cached by part 1).
    let env_all = TestEnv::new();
    let mut engine_all = attached(&env_all);
    let all_settings = crawl_settings(
        &resolve,
        &json!({
            "warc": { "enabled": true, "content": "all" },
            "site_preferences": { "respect_robots_txt": true },
        }),
    );
    let (all_report, _) = run_code_free(
        &mut engine_all,
        "warc-all",
        &[seed(&seed_url)],
        &all_settings,
        None,
    );
    let _ = engine_all.finish();
    assert_eq!(all_report["result"]["lifecycle"], "finished");
    let all_dir = HomeLayout::of(env_all.home())
        .run_folder("warc-all")
        .join("warc");
    let all_files = warc_files_in(&all_dir);
    assert_eq!(all_files.len(), 1);
    let all_records = warc::read(&Bytes::from(std::fs::read(&all_files[0]).unwrap()), 100)
        .expect("all WARC parses");
    let all_uris: Vec<&str> = all_records
        .iter()
        .filter(|r| r.record_type() == RecordType::Response)
        .filter_map(warc::Record::target_uri)
        .collect();
    assert!(
        all_uris.iter().any(|u| u.ends_with("/robots.txt")),
        "robots.txt must be present in all mode: {all_uris:?}"
    );
    assert!(all_uris.iter().any(|u| u.ends_with("/old")));
    assert!(all_uris.iter().any(|u| u.ends_with("/new")));
}

/// Rolling over at `warc.max_file_size` writes a numbered sequence of valid
/// WARC 1.1 files that a Response recording replays offline to the same
/// Records.
///
/// Covers: setting:warc.max_file_size, setting:warc.enabled,
/// operation:crawl.start, operation:run.records
#[test]
fn warc_rollover_at_max_file_size_gives_a_replayable_sequence() {
    let env = TestEnv::new();
    let pad = "x".repeat(1200);
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/".to_owned(),
        Route::html(&format!(
            "<!doctype html><html><body><h1>Index</h1><p>{pad}</p><a href=\"/p1\">1</a><a href=\"/p2\">2</a><a href=\"/p3\">3</a></body></html>"
        )),
    );
    for idx in 1..=3 {
        routes.insert(
            format!("/p{idx}"),
            Route::html(&format!(
                "<!doctype html><html><body><h1>Page {idx}</h1><p>{pad}</p></body></html>"
            )),
        );
    }
    let site = LocalHttpSite::start(routes);
    let seed_url = site.url("/");
    let resolve = LocalHttpSite::resolve_map();

    let mut engine = attached(&env);
    let settings = crawl_settings(
        &resolve,
        &json!({
            "warc": {
                "enabled": true,
                "max_file_size": 512,
                "compression": "gzip",
            }
        }),
    );
    let (report, live_records) = run_code_free(
        &mut engine,
        "warc-rollover",
        &[seed(&seed_url)],
        &settings,
        None,
    );
    assert_eq!(report["result"]["lifecycle"], "finished");
    assert_eq!(live_records.len(), 4);

    let warc_dir = HomeLayout::of(env.home())
        .run_folder("warc-rollover")
        .join("warc");
    let files = warc_files_in(&warc_dir);
    assert!(
        files.len() >= 2,
        "expected rollover to produce >= 2 WARC files, got {}",
        files.len()
    );
    for file in &files {
        let recs = warc::read(&Bytes::from(std::fs::read(file).unwrap()), 100)
            .expect("each rolled-over WARC file must parse cleanly");
        assert_eq!(recs[0].record_type(), RecordType::Warcinfo);
    }

    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
        "warc": { "enabled": false },
    });
    let recording = json!({
        "mode": "replay",
        "path": warc_dir.display().to_string(),
    });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-rollover-replay",
        &[seed(&seed_url)],
        &replay_settings,
        Some(&recording),
    );
    let _ = engine.finish();
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "rollover replay report: {replay_report}"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records)
    );
}

fn warc_handler_settings(resolve: &Value, warc: &Value) -> Value {
    crawl_settings(
        resolve,
        &json!({
            "crawl": { "handler": { "concurrency": 1 } },
            "run_state": { "durability": "full" },
            "warc": warc,
        }),
    )
}

fn handler_start_params(run_id: &str, seeds: &[Value], settings: &Value) -> Value {
    json!({
        "run_id": run_id,
        "seeds": seeds,
        "labels": { "page": {} },
        "datasets": [{ "name": "pages" }],
        "settings": settings,
    })
}

fn push_url_record(ctx: &mut crate::site::HandlerContext<'_>, params: &Value) -> Value {
    let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
    ctx.push(params, "pages", json!({ "url": url }));
    json!({ "result": {} })
}

fn assert_warc_has_responses(path: &Path, expected_suffixes: &[&str]) {
    let parsed = warc::read(&Bytes::from(std::fs::read(path).unwrap()), 100)
        .expect("WARC file must parse cleanly");
    let response_uris: Vec<&str> = parsed
        .iter()
        .filter(|r| r.record_type() == RecordType::Response)
        .filter_map(warc::Record::target_uri)
        .collect();
    for suffix in expected_suffixes {
        assert!(
            response_uris.iter().any(|u| u.ends_with(suffix)),
            "WARC file missing response ending with {suffix}: {response_uris:?}"
        );
    }
}

fn two_page_site() -> LocalHttpSite {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/p1".to_owned(),
        Route::html("<!doctype html><html><body><h1>First</h1></body></html>"),
    );
    routes.insert(
        "/p2".to_owned(),
        Route::html("<!doctype html><html><body><h1>Second</h1></body></html>"),
    );
    LocalHttpSite::start(routes)
}

fn append_torn_tail(path: &Path) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(b"TORN_UNCOMMITTED_TAIL").unwrap();
    assert!(
        warc::read(&Bytes::from(std::fs::read(path).unwrap()), 100).is_err(),
        "torn tail must render the WARC unreadable before resume cuts it back"
    );
}

/// A mid-crawl WARC write failure after page 1 has committed stops the Run
/// resumably without committing page 2; any torn tail appended past the
/// committed length is cut back on resume, and resuming continues the exact
/// same WARC file with both pages' valid records. Changing `warc.compression`
/// on resume is refused because it is fixed for the Run.
///
/// Covers: story:6-303, setting:warc.folder, setting:warc.enabled, setting:warc.compression
#[test]
fn failed_warc_write_stops_run_resumably_and_resume_continues_same_files() {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-midcrawl");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let site = two_page_site();
    let resolve = LocalHttpSite::resolve_map();
    let seeds = [seed(&site.url("/p1")), seed(&site.url("/p2"))];
    let blocker = warc_dir.join("warc-failed-write-00002.warc.gz");

    let mut engine = attached(&env);
    let run1_settings = warc_handler_settings(
        &resolve,
        &json!({ "enabled": true, "content": "documents", "compression": "gzip", "max_file_size": 100 }),
    );

    let mut blocked_rollover = false;
    let mut handle_run1 =
        |ctx: &mut crate::site::HandlerContext<'_>, params: &Value| -> Option<Value> {
            let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
            if url.ends_with("/p2") && !blocked_rollover {
                assert_eq!(warc_files_in(&warc_dir).len(), 1);
                std::fs::create_dir(&blocker).unwrap();
                blocked_rollover = true;
            }
            Some(push_url_record(ctx, params))
        };
    let start1 = crate::site::call_handling(
        &mut engine,
        "start-1",
        "crawl.start",
        &handler_start_params("warc-failed-write", &seeds, &run1_settings),
        &mut handle_run1,
    );
    assert_eq!(start1["result"]["started_as"], "new", "{start1}");
    let stopped = crate::site::call_handling(
        &mut engine,
        "finish-1",
        "run.finish",
        &json!({ "run_id": "warc-failed-write" }),
        &mut handle_run1,
    );
    assert!(blocked_rollover, "handler must have reached /p2");
    assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
    assert_eq!(stopped["result"]["stop_reason"]["kind"], "resources");
    assert_eq!(stopped["result"]["stop_reason"]["resource"], "storage");
    assert_eq!(read_records(&mut engine, "warc-failed-write").len(), 1);

    std::fs::remove_dir(&blocker).unwrap();
    let existing = warc_files_in(&warc_dir);
    assert_eq!(existing.len(), 1);
    let warc_path = existing[0].clone();
    append_torn_tail(&warc_path);

    // Changing `warc.compression` on resume is refused (`fixed_for_run: true`).
    let bad_compression =
        warc_handler_settings(&resolve, &json!({ "enabled": true, "compression": "none" }));
    let refused = engine.call(
        "resume-bad-compression",
        "crawl.start",
        &handler_start_params("warc-failed-write", &seeds, &bad_compression),
        &mut |_| None,
    );
    assert!(refused.get("error").is_some(), "{refused}");

    let run2_settings = warc_handler_settings(
        &resolve,
        &json!({ "enabled": true, "content": "documents", "compression": "gzip", "max_file_size": 1_048_576 }),
    );
    let mut handle_run2 = |ctx: &mut crate::site::HandlerContext<'_>,
                           params: &Value|
     -> Option<Value> { Some(push_url_record(ctx, params)) };
    let resumed_start = crate::site::call_handling(
        &mut engine,
        "start-2",
        "crawl.start",
        &handler_start_params("warc-failed-write", &seeds, &run2_settings),
        &mut handle_run2,
    );
    assert_eq!(resumed_start["result"]["started_as"], "resumed");
    let resumed = crate::site::call_handling(
        &mut engine,
        "finish-2",
        "run.finish",
        &json!({ "run_id": "warc-failed-write" }),
        &mut handle_run2,
    );
    let records = read_records(&mut engine, "warc-failed-write");
    let _ = engine.finish();
    assert_eq!(resumed["result"]["lifecycle"], "finished", "{resumed}");
    assert_eq!(records.len(), 2);
    assert_eq!(warc_files_in(&warc_dir), vec![warc_path.clone()]);
    assert_warc_has_responses(&warc_path, &["/p1", "/p2"]);
}

#[cfg(target_os = "linux")]
fn drive_until_critical_stop(
    engine: &mut Attached,
    env: &TestEnv,
    pid: u32,
    critical_room: u64,
    mut pending_handles: Vec<Value>,
) -> (Value, PathBuf) {
    let mut filler = None;
    let mut held_p2: Option<Value> = None;
    let mut saw_critical = false;
    let mut pushes = 0usize;
    let mut send_reply = |engine: &mut Attached, request: &Value, pending: &mut Vec<Value>| {
        pushes += 1;
        let url = request["params"]["crawl_request"]["url"]
            .as_str()
            .unwrap_or_default();
        crate::site::push_and_reply(
            engine,
            request,
            &format!("push-crit-{pushes}"),
            "pages",
            json!({ "url": url }),
            pending,
        );
    };

    let stopped = loop {
        let msg = pending_handles
            .pop()
            .unwrap_or_else(|| engine.next().expect("engine closed before finish-1"));
        if msg["id"] == "finish-1" {
            break msg;
        }
        if let Some(events) = msg["params"]["events"].as_array() {
            if !saw_critical
                && events.iter().any(|ev| {
                    ev["event"] == "run.progress" && ev["data"]["storage"]["level"] == "critical"
                })
            {
                saw_critical = true;
                if let Some(request) = held_p2.take() {
                    send_reply(engine, &request, &mut pending_handles);
                }
            }
            continue;
        }
        if msg.get("id").is_some()
            && msg
                .get("params")
                .and_then(|p| p.get("crawl_request"))
                .is_some()
        {
            let url = msg["params"]["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default();
            if url.ends_with("/p2") && filler.is_none() {
                filler = Some(fill_filesystem(pid, env.home(), critical_room));
                held_p2 = Some(msg);
            } else {
                send_reply(engine, &msg, &mut pending_handles);
            }
        }
    };
    assert!(saw_critical, "governor must have observed critical storage");
    (stopped, filler.expect("filler created"))
}

/// When WARC's filesystem reaches `critical` mid-crawl (after page 1 has
/// committed), the Run stops resumably; once space is freed, resuming continues
/// the exact same WARC file and finishes with valid records from both halves.
///
/// Covers: story:6-303, setting:warc.enabled, setting:storage.critical_free
#[cfg(target_os = "linux")]
#[test]
fn warc_filesystem_at_critical_stops_run_resumably_and_resume_continues() {
    const MIB: u64 = 1 << 20;
    const SIZE: u64 = 64 * MIB;
    const CRITICAL_ROOM: u64 = 10 * MIB;

    let env = TestEnv::new();
    env.user_configuration(
        "storage.low_free = 41943040\n\
         storage.critical_free = 20971520\n\
         governor.sample_interval = 100\n",
    );

    let mut routes = BTreeMap::from([(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    )]);
    for (path, label) in [("/p1", "Page 1"), ("/p2", "Page 2"), ("/p3", "Page 3")] {
        let html = format!("<!doctype html><html><body><h1>{label}</h1></body></html>");
        routes.insert(path.to_owned(), Route::html(&html));
    }
    let site = LocalHttpSite::start(routes);

    let mut command = tmpfs_mounted_home(&env, SIZE, FOXHOUND);
    command.arg("attached-engine");
    let mut engine = Attached::spawned(&env, MESSAGE_DEADLINE, &mut command);
    let pid = engine.pid();
    engine.send(&goodfetch_test_client::hello(
        goodfetch_protocol::catalog::Product::Foxhound,
    ));
    let _ = engine.next();
    engine.send(
        &json!({ "jsonrpc": "2.0", "id": "sub", "method": "events.subscribe", "params": {} }),
    );
    engine.send(&json!({ "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "sub", "credits": 10_000 } }));

    let settings = warc_handler_settings(
        &LocalHttpSite::resolve_map(),
        &json!({ "enabled": true, "compression": "gzip" }),
    );
    let seeds = [
        seed(&site.url("/p1")),
        seed(&site.url("/p2")),
        seed(&site.url("/p3")),
    ];
    let start_params = handler_start_params("warc-critical", &seeds, &settings);
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "start-1", "method": "crawl.start", "params": start_params,
    }));

    let mut pending_handles = Vec::new();
    let started = loop {
        let msg = engine.next().expect("engine closed before start-1");
        if msg["id"] == "start-1" {
            break msg;
        }
        if msg
            .get("params")
            .and_then(|p| p.get("crawl_request"))
            .is_some()
        {
            pending_handles.push(msg);
        }
    };
    assert_eq!(started["result"]["started_as"], "new", "{started}");

    engine.send(&json!({
        "jsonrpc": "2.0", "id": "finish-1", "method": "run.finish",
        "params": { "run_id": "warc-critical" }
    }));
    let (stopped, filler) =
        drive_until_critical_stop(&mut engine, &env, pid, CRITICAL_ROOM, pending_handles);
    assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
    assert_eq!(stopped["result"]["stop_reason"]["kind"], "resources");
    assert_eq!(stopped["result"]["stop_reason"]["resource"], "storage");

    free_filesystem(&filler);

    let mut handle_resume = |ctx: &mut crate::site::HandlerContext<'_>, params: &Value| {
        Some(push_url_record(ctx, params))
    };
    let resumed_start = crate::site::call_handling(
        &mut engine,
        "start-2",
        "crawl.start",
        &start_params,
        &mut handle_resume,
    );
    assert_eq!(resumed_start["result"]["started_as"], "resumed");
    let resumed = crate::site::call_handling(
        &mut engine,
        "finish-2",
        "run.finish",
        &json!({ "run_id": "warc-critical" }),
        &mut handle_resume,
    );
    let records = read_records(&mut engine, "warc-critical");
    assert_eq!(resumed["result"]["lifecycle"], "finished");
    assert_eq!(records.len(), 3);

    let warc_dir = inside_mount(
        pid,
        &HomeLayout::of(env.home())
            .run_folder("warc-critical")
            .join("warc"),
    );
    let files = warc_files_in(&warc_dir);
    assert_eq!(files.len(), 1);
    assert_warc_has_responses(&files[0], &["/p1", "/p2", "/p3"]);
    let _ = engine.finish();
}

fn assert_secret_warc_masked_and_clean(path: &Path, canaries: &Canaries) {
    let raw = std::fs::read(path).unwrap();
    let parsed = warc::read(&Bytes::from(raw), 100).expect("WARC parses cleanly");
    let secret_req = parsed
        .iter()
        .find(|r| {
            r.record_type() == RecordType::Request
                && r.target_uri().is_some_and(|u| u.ends_with("/secret"))
        })
        .expect("WARC must contain Request record for /secret");
    let secret_resp = parsed
        .iter()
        .find(|r| {
            r.record_type() == RecordType::Response
                && r.target_uri().is_some_and(|u| u.ends_with("/secret"))
        })
        .expect("WARC must contain Response record for /secret");

    assert!(String::from_utf8_lossy(secret_req.block()).contains("%warc_canary%"));
    assert!(String::from_utf8_lossy(secret_resp.block()).contains("%warc_canary%"));

    let mut outputs: Vec<Output<'_>> = vec![Output::Path(path)];
    for record in &parsed {
        outputs.push(Output::Bytes {
            name: "warc-block",
            bytes: record.block(),
        });
    }
    let leaks = canaries.leaks(&outputs).unwrap();
    assert!(
        leaks.is_empty(),
        "secret or cookie canary leaked into WARC file (raw or decoded): {leaks:?}"
    );
}

/// Secret canaries (in all `Canaries` encodings) and raw `Set-Cookie` values
/// never appear in written WARC files (neither raw nor decompressed), while the
/// `/secret` request and response ARE recorded with masked/redacted values
/// (ADR 0067, #379).
///
/// Covers: story:6-303, setting:warc.enabled
#[test]
fn secret_canaries_are_absent_from_warc_files() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let header_canary = canaries.plant(SecretKind::HeaderValue).value().to_owned();
    let cookie_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/secret".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![
                ("Content-Type".to_owned(), "text/html; charset=utf-8".to_owned()),
                ("X-Echoed".to_owned(), format!("token={header_canary}")),
                (
                    "Set-Cookie".to_owned(),
                    format!("sid={cookie_canary}; Path=/; HttpOnly"),
                ),
            ],
            body: format!(
                "<!doctype html><html><body><h1>Secret</h1><p>Leaked: {header_canary}</p></body></html>"
            )
            .into_bytes(),
        },
    );
    let site = LocalHttpSite::start(routes);

    let mut engine = attached_with(&env, None, |cmd| {
        cmd.env("WARC_TEST_CANARY", &header_canary);
    });
    let settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "warc": { "enabled": true, "compression": "gzip" },
            "secrets": {
                "placeholders": {
                    "warc_canary": {
                        "reference": "env:WARC_TEST_CANARY",
                        "domains": ["warc.test"],
                    }
                }
            }
        }),
    );
    let mut handle = |ctx: &mut crate::site::HandlerContext<'_>, params: &Value| -> Option<Value> {
        if params.get("hook").is_some() {
            Some(json!({
                "result": {
                    "secret_headers": {
                        "X-Auth-Canary": { "form": "value", "placeholder": "warc_canary" }
                    }
                }
            }))
        } else {
            Some(push_url_record(ctx, params))
        }
    };
    let started = crate::site::call_handling(
        &mut engine,
        "start",
        "crawl.start",
        &json!({
            "run_id": "warc-canary",
            "seeds": [{ "url": site.url("/secret"), "label": "page" }],
            "labels": { "page": {} },
            "datasets": [{ "name": "pages" }],
            "hooks": [{ "name": "sign", "stage": "before_request" }],
            "settings": settings,
        }),
        &mut handle,
    );
    assert!(started.get("result").is_some(), "start failed: {started}");
    let report = crate::site::call_handling(
        &mut engine,
        "finish",
        "run.finish",
        &json!({ "run_id": "warc-canary" }),
        &mut handle,
    );
    let records = read_records(&mut engine, "warc-canary");
    let _ = engine.finish();
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(records.len(), 1);

    let warc_dir = HomeLayout::of(env.home())
        .run_folder("warc-canary")
        .join("warc");
    let files = warc_files_in(&warc_dir);
    assert_eq!(files.len(), 1);
    assert_secret_warc_masked_and_clean(&files[0], &canaries);
}

/// Starts a Foxhound foreground Daemon with an ops listener and `warc.folder`
/// mounted on its own tmpfs of `size` bytes while home/run state stays on the
/// normal disk.
#[cfg(target_os = "linux")]
fn start_ops_daemon_with_warc_mount(
    env: &TestEnv,
    warc_dir: &Path,
    size: u64,
) -> (
    Foreground,
    SocketAddr,
    String,
    goodfetch_test_support::DaemonEndpoint,
    String,
) {
    std::fs::create_dir_all(warc_dir).unwrap();
    env.user_configuration(&format!(
        "storage.low_free = 41943040\n\
         storage.critical_free = 20971520\n\
         governor.sample_interval = 100\n\
         daemon.address = \"127.0.0.1:0\"\n\
         ops.address = \"127.0.0.1:0\"\n\
         warc.folder = \"{}\"\n",
        warc_dir.display(),
    ));
    let mut command = tmpfs_mounted(env, warc_dir, size, FOXHOUND);
    command.args(["daemon", "run"]);
    command.env("GOODFETCH_BROWSERS_PATH", browser_cache(env).unwrap());
    let mut daemon = Foreground::spawned(env, &mut command);
    let ops_addr: SocketAddr = daemon.logged_record("the ops listener serves")["address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let daemon_addr: SocketAddr = daemon.logged_record("the foreground Daemon serves")["endpoint"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let endpoint = goodfetch_test_support::DaemonEndpoint::Tcp(daemon_addr);
    let ops_token =
        std::fs::read_to_string(HomeLayout::of(env.home()).daemon_file(DaemonFile::OpsToken))
            .unwrap();
    let daemon_token =
        std::fs::read_to_string(HomeLayout::of(env.home()).daemon_file(DaemonFile::Token)).unwrap();
    (daemon, ops_addr, ops_token, endpoint, daemon_token)
}

#[cfg(target_os = "linux")]
fn assert_storage_level(metrics: &StorageMetrics, holds: &str, expected: &str) {
    assert_eq!(
        metrics
            .get(&("goodfetch_storage_level".to_owned(), holds.to_owned()))
            .map(String::as_str),
        Some(expected),
        "{metrics:#?}"
    );
}

/// Storage conformance "WARC only" case (ADR 0122, spec #584, #1366): when only
/// the WARC folder's filesystem is full on a Foxhound Daemon, the ops listener
/// reports `goodfetch.storage.level{holds="warc"}` at `critical` (2) while
/// `holds="run_state"` stays `normal` (0), `/readyz` stays 200 (per its
/// run-state rule), and a crawl with WARC enabled stops resumably; once space
/// is freed, `holds="warc"` returns to `normal` (0) and resuming finishes the
/// crawl with valid WARC output.
///
/// Covers: story:13-214, setting:warc.folder, setting:warc.enabled, setting:storage.critical_free, setting:ops.address
#[cfg(target_os = "linux")]
#[test]
fn warc_only_storage_critical_reports_holds_warc_while_readyz_follows_run_state() {
    const MIB: u64 = 1 << 20;
    const SIZE: u64 = 64 * MIB;
    const CRITICAL_ROOM: u64 = 10 * MIB;

    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-mount");
    let (mut daemon, ops_addr, ops_token, endpoint, daemon_token) =
        start_ops_daemon_with_warc_mount(&env, &warc_dir, SIZE);
    let pid = daemon.process.child().id();

    let site = LocalHttpSite::start(BTreeMap::from([
        (
            "/robots.txt".to_owned(),
            Route::text("User-agent: *\nAllow: /\n"),
        ),
        (
            "/p1".to_owned(),
            Route::html("<!doctype html><html><body><h1>Page 1</h1></body></html>"),
        ),
    ]));

    let normal = wait_storage_metrics_at(ops_addr, &ops_token, pid, &warc_dir, "warc", "0");
    assert_storage_level(&normal, "run_state", "0");
    assert_eq!(ops_get(ops_addr, "/readyz", None).0, 200);

    let filler = fill_filesystem(pid, &warc_dir, CRITICAL_ROOM);
    let critical = wait_storage_metrics_at(ops_addr, &ops_token, pid, &warc_dir, "warc", "2");
    assert_storage_level(&critical, "run_state", "0");
    assert_eq!(ops_get(ops_addr, "/readyz", None).0, 200);

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Foxhound).token(&daemon_token),
    );
    let settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({ "warc": { "enabled": true, "compression": "gzip" } }),
    );
    let start_params = json!({
        "run_id": "warc-only-ops",
        "seeds": [seed(&site.url("/p1"))],
        "labels": { "page": {} },
        "datasets": [{ "name": "pages" }],
        "settings": settings,
    });
    let mut handle = |ctx: &mut crate::site::HandlerContext<'_>, params: &Value| -> Option<Value> {
        let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
        ctx.push(params, "pages", json!({ "url": url }));
        Some(json!({ "result": {} }))
    };
    let started = crate::site::call_handling(
        &mut client,
        "start-1",
        "crawl.start",
        &start_params,
        &mut handle,
    );
    assert_eq!(started["result"]["started_as"], "new", "{started}");
    let stopped = crate::site::call_handling(
        &mut client,
        "finish-1",
        "run.finish",
        &json!({ "run_id": "warc-only-ops" }),
        &mut handle,
    );
    assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
    assert_eq!(
        stopped["result"]["stop_reason"]["kind"], "resources",
        "{stopped}"
    );
    assert_eq!(
        stopped["result"]["stop_reason"]["resource"], "storage",
        "{stopped}"
    );

    free_filesystem(&filler);
    wait_storage_metrics_at(ops_addr, &ops_token, pid, &warc_dir, "warc", "0");

    let resumed = crate::site::call_handling(
        &mut client,
        "start-2",
        "crawl.start",
        &start_params,
        &mut handle,
    );
    assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
    let finished = crate::site::call_handling(
        &mut client,
        "finish-2",
        "run.finish",
        &json!({ "run_id": "warc-only-ops" }),
        &mut handle,
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    let files = warc_files_in(&inside_mount(pid, &warc_dir));
    assert_eq!(files.len(), 1, "expected 1 WARC file after resume");
    let parsed = warc::read(&Bytes::from(std::fs::read(&files[0]).unwrap()), 100)
        .expect("WARC must parse cleanly");
    assert!(
        parsed
            .iter()
            .any(|r| r.record_type() == RecordType::Response)
    );

    drop(client);
    assert!(daemon.terminate());
}

/// An Attached Foxhound engine with Chrome for Testing from the test cache.
fn browser_attached(env: &TestEnv) -> Attached {
    let cache = browser_cache(env).expect("Playwright's Chrome for Testing is installed");
    attached_with(env, Some(std::time::Duration::from_secs(60)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    })
}

/// Minimal valid 1x1 transparent PNG (67 bytes).
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// Minimal non-empty font payload served with `font/woff2` so Chrome fetches it
/// when referenced by an active `@font-face` rule.
const TINY_WOFF2: &[u8] = b"wOF2\x00\x01\x00\x00\x00\x00\x00\x30\x00\x00\x00\x00\x00\x00\x00\x00";

/// Multi-page site with subresources (CSS, JS, PNG image, WOFF2 font, redirect
/// and `robots.txt`) for browser-tier WARC tests.
fn browser_subresource_site() -> LocalHttpSite {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/".to_owned(),
        Route::html(
            "<!doctype html><html><head><title>Browser Home</title>\
             <link rel=\"icon\" href=\"data:,\">\
             <link rel=\"stylesheet\" href=\"/style.css\">\
             <script src=\"/app.js\"></script>\
             </head><body><main>\
             <h1 class=\"fancy\">Browser Home</h1>\
             <p>Browser home content for WARC archiving and offline replay.</p>\
             <img src=\"/logo.png\" alt=\"Logo\" width=\"1\" height=\"1\">\
             <a href=\"/redirect\">Follow redirect</a>\
             </main></body></html>",
        ),
    );
    routes.insert("/redirect".to_owned(), Route::redirect("/page2"));
    routes.insert(
        "/page2".to_owned(),
        Route::html(
            "<!doctype html><html><head><title>Browser Two</title>\
             <link rel=\"icon\" href=\"data:,\"></head>\
             <body><main><h1>Browser Two</h1>\
             <p>Second browser page reached through a redirect hop.</p>\
             </main></body></html>",
        ),
    );
    routes.insert(
        "/style.css".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "text/css".to_owned())],
            body: b"@font-face { font-family: 'WarcFont'; src: url('/font.woff2') format('woff2'); }\n\
                    h1.fancy { font-family: 'WarcFont', sans-serif; }\n"
                .to_vec(),
        },
    );
    routes.insert(
        "/app.js".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![(
                "Content-Type".to_owned(),
                "application/javascript".to_owned(),
            )],
            body: b"document.documentElement.dataset.warcScript = 'ok';\n".to_vec(),
        },
    );
    routes.insert(
        "/logo.png".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "image/png".to_owned())],
            body: TINY_PNG.to_vec(),
        },
    );
    routes.insert(
        "/font.woff2".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "font/woff2".to_owned())],
            body: TINY_WOFF2.to_vec(),
        },
    );
    LocalHttpSite::start(routes)
}

fn all_warc_response_uris(dir: &Path) -> Vec<String> {
    let mut uris = Vec::new();
    for file in warc_files_in(dir) {
        let bytes = std::fs::read(&file).expect("read WARC file");
        let records =
            warc::read(&Bytes::from(bytes), 100).expect("WARC file must parse cleanly as WARC 1.1");
        assert!(
            records
                .iter()
                .any(|r| r.record_type() == RecordType::Warcinfo),
            "every WARC file must carry warcinfo: {}",
            file.display()
        );
        for record in records {
            if record.record_type() == RecordType::Response
                && let Some(uri) = record.target_uri()
            {
                uris.push(uri.to_owned());
            }
        }
    }
    uris
}

/// Browser-tier crawl with `warc.enabled: true` and `warc.content: all`
/// archives the documents, redirect hop, stylesheet, script, image and font
/// into WARC 1.1, and replays offline to the exact same Records after the
/// origin server is shut down (ADRs 0105, 0122; #1037).
///
/// Covers: story:6-302, setting:warc.enabled, setting:warc.content
#[test]
fn browser_crawl_writes_warc_1_1_with_images_and_fonts_and_replays_offline() {
    let site = browser_subresource_site();
    let seed_url = site.url("/");
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-browser-all");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let live_settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "fetch": { "tier": "browser" },
            "warc": {
                "enabled": true,
                "content": "all",
                "compression": "gzip",
            },
        }),
    );

    let mut engine = browser_attached(&env);
    let (live_report, live_records) = run_code_free(
        &mut engine,
        "warc-browser-live",
        &[seed(&seed_url)],
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert_eq!(
        live_records.len(),
        2,
        "expected 2 crawled pages: {live_records:?}"
    );

    let response_uris = all_warc_response_uris(&warc_dir);
    for expected in [
        "/",
        "/redirect",
        "/page2",
        "/style.css",
        "/app.js",
        "/logo.png",
        "/font.woff2",
    ] {
        assert!(
            response_uris.iter().any(|u| u.ends_with(expected)),
            "warc.content=all on browser tier must record `{expected}`; got {response_uris:?}"
        );
    }

    // Shut down the server completely so replay cannot reach any network endpoint.
    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "browser" },
        "politeness": { "domain": { "delay": 0 } },
    });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-browser-replay",
        &[seed(&seed_url)],
        &replay_settings,
        Some(&json!({
            "mode": "replay",
            "path": warc_dir.to_string_lossy(),
        })),
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "browser-tier replay from WARC must finish cleanly: {replay_report}"
    );
    assert_no_recording_misses(&replay_report, "browser-tier WARC replay");
    assert!(
        replay_report["result"]["recording"]["responses_used"]
            .as_u64()
            .unwrap_or(0)
            >= 7,
        "expected documents, redirect, and subresources to be replayed from WARC: {replay_report}"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed browser-tier crawl must commit the same Records as the live crawl"
    );
}

/// On the browser tier, `warc.content: documents` records documents and their
/// redirect hops while excluding subresources such as images and fonts (#1037).
///
/// Covers: story:6-302, setting:warc.content
#[test]
fn browser_warc_content_documents_excludes_images_and_fonts() {
    let site = browser_subresource_site();
    let seed_url = site.url("/");
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-browser-docs");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "fetch": { "tier": "browser" },
            "warc": {
                "enabled": true,
                "content": "documents",
                "compression": "none",
            },
        }),
    );

    let mut engine = browser_attached(&env);
    let (report, records) = run_code_free(
        &mut engine,
        "warc-browser-docs",
        &[seed(&seed_url)],
        &settings,
        None,
    );
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(records.len(), 2, "expected 2 crawled pages: {records:?}");

    let response_uris = all_warc_response_uris(&warc_dir);
    for expected in ["/", "/redirect", "/page2"] {
        assert!(
            response_uris.iter().any(|u| u.ends_with(expected)),
            "warc.content=documents must include `{expected}`; got {response_uris:?}"
        );
    }
    for excluded in [
        "/logo.png",
        "/font.woff2",
        "/style.css",
        "/app.js",
        "/robots.txt",
    ] {
        assert!(
            !response_uris.iter().any(|u| u.ends_with(excluded)),
            "warc.content=documents must exclude `{excluded}`; got {response_uris:?}"
        );
    }
}

/// A browser-tier crawl against the Proving ground with `warc.enabled: true`
/// replays from its own WARC and commits the exact same Records while the
/// Proving ground receives zero requests during replay (#1037).
///
/// Covers: story:6-302, setting:warc.enabled
#[test]
fn browser_crawl_against_proving_ground_replays_from_warc_with_zero_proving_ground_requests() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 1037).expect("Proving ground starts");
    let warc_dir = env.folder().join("warc-pg-browser");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    let private_ranges: Vec<Value> = resolve.keys().map(|k| json!(k)).collect();
    let start_url = proving_ground.url("shop.test", "/");

    let live_settings = json!({
        "fetch": { "tier": "browser" },
        "crawl": { "max_requests": 3 },
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
        "politeness": { "domain": { "delay": 0 } },
        "warc": {
            "enabled": true,
            "content": "all",
            "compression": "gzip",
        },
    });

    let mut engine = browser_attached(&env);
    let (live_report, live_records) = run_code_free(
        &mut engine,
        "warc-pg-live",
        &[seed(&start_url)],
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert!(
        !live_records.is_empty(),
        "live browser-tier crawl must commit Records"
    );
    let hits_after_live = proving_ground
        .received_requests()
        .expect("read received requests")
        .of_the_case()
        .count();
    assert!(
        hits_after_live > 0,
        "live crawl must have sent requests to the Proving ground"
    );

    // Replay with no `network.resolve` so every Proving ground host is answered
    // solely from the WARC recording while the Proving ground stays running.
    let replay_settings = json!({
        "fetch": { "tier": "browser" },
        "crawl": { "max_requests": 3 },
        "politeness": { "domain": { "delay": 0 } },
    });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-pg-replay",
        &[seed(&start_url)],
        &replay_settings,
        Some(&json!({
            "mode": "replay",
            "path": warc_dir.to_string_lossy(),
        })),
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "{replay_report}"
    );
    assert_eq!(
        replay_report["result"]["recording"]["mode"], "replay",
        "{replay_report}"
    );
    // Chrome may request `/favicon.ico` asynchronously after `load` on Proving
    // ground pages (see `sdk/response_recordings.rs`); every real page and
    // subresource request must replay with zero misses.
    let non_favicon_misses: Vec<&str> = replay_report["result"]["recording"]
        .get("misses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|miss| !miss.ends_with("/favicon.ico"))
        .collect();
    assert!(
        non_favicon_misses.is_empty(),
        "Proving ground WARC replay must have zero non-favicon misses; got {non_favicon_misses:?} in {replay_report}"
    );
    assert_eq!(
        proving_ground
            .received_requests()
            .expect("read received requests after replay")
            .of_the_case()
            .count(),
        hits_after_live,
        "Proving ground must receive zero requests during WARC replay"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed browser-tier crawl must visit the same pages and commit the same Records"
    );
}

fn browser_fetch_gzip_site() -> LocalHttpSite {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    let compress = |html: &str| -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(html.as_bytes()).unwrap();
        encoder.finish().unwrap()
    };

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("Content-Encoding".to_owned(), "gzip".to_owned()),
            ],
            body: compress(
                "<!doctype html><html><head><title>BF Home</title></head>\
                 <body><main><h1>BF Home</h1>\
                 <p>Gzipped browser-fetch page archived to WARC.</p>\
                 <a href=\"/next\">Next</a></main></body></html>",
            ),
        },
    );
    routes.insert(
        "/next".to_owned(),
        Route::html(
            "<!doctype html><html><head><title>BF Next</title></head>\
             <body><main><h1>BF Next</h1><p>Second browser-fetch page.</p></main></body></html>",
        ),
    );
    LocalHttpSite::start(routes)
}

/// The `browser_fetch` tier writes WARC 1.1 (stripping stale `Content-Encoding`
/// headers on browser-decoded bodies) that replays offline cleanly (#1037).
///
/// Covers: story:6-302, setting:warc.enabled
#[test]
fn browser_fetch_crawl_writes_warc_1_1_that_replays_offline() {
    let site = browser_fetch_gzip_site();
    let seed_url = site.url("/");
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-browser-fetch");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let live_settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "fetch": { "tier": "browser_fetch" },
            "consent": { "handling": "off" },
            "warc": {
                "enabled": true,
                "content": "all",
                "compression": "gzip",
            },
        }),
    );

    let mut engine = browser_attached(&env);
    let (live_report, live_records) = run_code_free(
        &mut engine,
        "warc-bf-live",
        &[seed(&seed_url)],
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert_eq!(live_records.len(), 2, "{live_records:?}");

    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "browser_fetch" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
    });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-bf-replay",
        &[seed(&seed_url)],
        &replay_settings,
        Some(&json!({
            "mode": "replay",
            "path": warc_dir.to_string_lossy(),
        })),
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "browser_fetch replay from WARC must finish cleanly: {replay_report}"
    );
    assert_no_recording_misses(&replay_report, "browser_fetch WARC replay");
    assert!(
        replay_report["result"]["recording"]["responses_used"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "{replay_report}"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed browser_fetch crawl must commit the same Records"
    );
}

struct HandlerCtx<'a> {
    engine: &'a mut Attached,
    calls: &'a mut u32,
}

impl HandlerCtx<'_> {
    fn engine(&mut self) -> &mut Attached {
        self.engine
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        *self.calls += 1;
        let id = format!("warc-inside-{}", self.calls);
        self.engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let reply = self.engine.next().expect("engine replied to handler call");
            if reply.get("id").is_none() {
                continue;
            }
            assert_eq!(reply["id"], id, "{reply}");
            return reply;
        }
    }

    fn push(&mut self, handle: &Value, dataset: &str, data: &Value) {
        let reply = self.call(
            "crawl_request.push",
            &json!({
                "run_id": handle["run_id"],
                "crawl_request_id": handle["crawl_request"]["id"],
                "lease_epoch": handle["lease_epoch"],
                "dataset": dataset,
                "records": [data],
            }),
        );
        assert!(reply.get("result").is_some(), "push failed: {reply}");
    }
}

fn run_with_handler(
    engine: &mut Attached,
    run_id: &str,
    seeds: &[Value],
    labels: &Value,
    settings: &Value,
    recording: Option<&Value>,
    handle: &mut dyn FnMut(&mut HandlerCtx<'_>, &Value) -> Value,
) -> (Value, Vec<Value>) {
    let mut params = json!({
        "run_id": run_id,
        "seeds": seeds,
        "labels": labels,
        "datasets": [{ "name": "pages" }],
        "settings": settings,
    });
    if let Some(rec) = recording {
        params["recording"] = rec.clone();
    }
    let started = engine.call("start", "crawl.start", &params, &mut |incoming| {
        panic!("unexpected handler request during crawl.start: {incoming}");
    });
    assert!(
        started.get("result").is_some(),
        "crawl.start failed: {started}"
    );
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "finish",
        "method": "run.finish",
        "params": { "run_id": run_id },
    }));
    let mut calls = 0_u32;
    let report = loop {
        let incoming = engine
            .next()
            .expect("engine closed before run.finish replied");
        if incoming.get("id") == Some(&json!("finish")) {
            break incoming;
        }
        if incoming["method"] == "crawl_request.handle" {
            let mut inside = HandlerCtx {
                engine,
                calls: &mut calls,
            };
            let mut reply = handle(&mut inside, &incoming["params"]);
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = incoming["id"].clone();
            engine.send(&reply);
        }
    };
    let records = read_records(engine, run_id);
    (report, records)
}

fn discovered_api_scroll_site() -> LocalHttpSite {
    let mut routes = BTreeMap::new();
    for n in 1..=3 {
        let html = format!(
            "<!doctype html><html><head><title>Scroll {n}</title><link rel=\"icon\" href=\"data:,\"></head>\
             <body><ul id=\"items\"></ul><script>\
             (async () => {{\
               for (let p = 1; p <= 2; p++) {{\
                 const r = await fetch('/api/scroll/{n}?page=' + p);\
                 const d = await r.json();\
                 if (!d.items.length) break;\
               }}\
             }})();\
             </script></body></html>"
        );
        routes.insert(format!("/scroll/{n}"), Route::html(&html));
        for (page, items) in [
            (1, json!([format!("s{n}-1"), format!("s{n}-2")])),
            (2, json!([format!("s{n}-3"), format!("s{n}-4")])),
            (3, json!([])),
        ] {
            let body = serde_json::to_vec(&json!({ "items": items })).unwrap();
            routes.insert(
                format!("/api/scroll/{n}?page={page}"),
                Route {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                    body,
                },
            );
        }
    }
    LocalHttpSite::start(routes)
}

fn handle_discovered_api_scroll(inside: &mut HandlerCtx<'_>, handle: &Value) -> Value {
    let page_id = handle["page_id"].clone();
    let engine = inside.engine();
    let patterns = [r"/api/scroll/\d+\?page=1$", r"/api/scroll/\d+\?page=2$"];
    for (index, pattern) in patterns.iter().enumerate() {
        engine.send(&json!({
            "jsonrpc": "2.0", "id": format!("fin-{index}"),
            "method": "page.wait_for_request_finished",
            "params": {
                "page_id": page_id,
                "url": { "kind": "regex", "pattern": pattern },
                "timeout": 15_000,
            },
        }));
    }
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "reload", "method": "page.reload",
        "params": { "page_id": page_id },
    }));
    let mut replies = BTreeMap::new();
    while replies.len() < 3 {
        let reply = engine.next().unwrap();
        let Some(id) = reply["id"].as_str() else {
            continue;
        };
        replies.insert(id.to_owned(), reply);
    }
    let mut items = Vec::new();
    for index in 0..2 {
        let response = &replies[&format!("fin-{index}")]["result"]["response"];
        let read = inside.call(
            "response.body",
            &json!({ "page_id": page_id, "request_id": response["request_id"] }),
        );
        let path = read["result"]["path"]
            .as_str()
            .unwrap_or_else(|| panic!("no body path: {read}"));
        let body: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        items.extend(body["items"].as_array().into_iter().flatten().cloned());
    }
    inside.push(
        handle,
        "pages",
        &json!({ "url": handle["crawl_request"]["url"], "items": items }),
    );
    json!({ "result": {} })
}

fn provenance_tier_choices(env: &TestEnv, run_id: &str) -> Vec<String> {
    tiers(env, run_id)
        .iter()
        .map(|entry| {
            format!(
                "{} {}",
                entry[1].as_str().unwrap(),
                entry[2].as_str().unwrap()
            )
        })
        .collect()
}

fn sort_item_records(records: &[Value]) -> BTreeMap<String, Value> {
    records
        .iter()
        .map(|r| {
            (
                r["url"].as_str().unwrap_or_default().to_owned(),
                r["items"].clone(),
            )
        })
        .collect()
}

/// The `discovered_api` tier writes WARC 1.1 across both its initial browser
/// sample and its replayed HTTP API calls, and replays offline from that WARC
/// to commit the exact same Records with zero misses (ADR 0105; #1037).
///
/// Covers: story:6-302, setting:fetch.tier, setting:warc.enabled
#[test]
fn discovered_api_crawl_writes_warc_1_1_and_replays_offline() {
    let site = discovered_api_scroll_site();
    let seeds: Vec<Value> = (1..=3)
        .map(|n| json!({ "url": site.url(&format!("/scroll/{n}")), "label": "scroll" }))
        .collect();
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-discovered-api");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let live_settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "fetch": { "tier": "discovered_api" },
            "consent": { "handling": "off" },
            "crawl": { "handler": { "concurrency": 1 } },
            "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
            "warc": {
                "enabled": true,
                "content": "all",
                "compression": "gzip",
            },
        }),
    );

    let mut engine = browser_attached(&env);
    let (live_report, live_records) = run_with_handler(
        &mut engine,
        "warc-api-live",
        &seeds,
        &json!({ "scroll": {} }),
        &live_settings,
        None,
        &mut handle_discovered_api_scroll,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    let expected_tiers = vec![
        "browser sample",
        "discovered_api forced",
        "discovered_api forced",
    ];
    assert_eq!(
        provenance_tier_choices(&env, "warc-api-live"),
        expected_tiers,
        "expected browser sample followed by discovered_api replays"
    );

    let response_uris = all_warc_response_uris(&warc_dir);
    for expected in [
        "/scroll/1",
        "/api/scroll/1?page=1",
        "/api/scroll/2?page=1",
        "/api/scroll/3?page=1",
    ] {
        assert!(
            response_uris.iter().any(|u| u.ends_with(expected)),
            "discovered_api WARC must archive `{expected}`; got {response_uris:?}"
        );
    }

    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "discovered_api" },
        "consent": { "handling": "off" },
        "crawl": { "handler": { "concurrency": 1 } },
        "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let (replay_report, replay_records) = run_with_handler(
        &mut engine,
        "warc-api-replay",
        &seeds,
        &json!({ "scroll": {} }),
        &replay_settings,
        Some(&json!({
            "mode": "replay",
            "path": warc_dir.to_string_lossy(),
        })),
        &mut handle_discovered_api_scroll,
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "discovered_api WARC replay must finish cleanly: {replay_report}"
    );
    assert_no_recording_misses(&replay_report, "discovered_api WARC replay");
    assert_eq!(
        provenance_tier_choices(&env, "warc-api-replay"),
        expected_tiers,
        "expected replay to run browser sample followed by discovered_api replays"
    );
    assert_eq!(
        sort_item_records(&replay_records),
        sort_item_records(&live_records),
        "replayed discovered_api crawl must commit the same Records as the live crawl"
    );
}

/// The `light_browser` tier writes WARC 1.1 that replays offline cleanly with
/// zero misses and identical committed Records (ADR 0105; #1037).
///
/// Lightpanda pins no Windows build, so this test runs on non-Windows targets.
///
/// Covers: story:6-302, setting:fetch.tier, setting:fetch.light_browser, setting:warc.enabled
#[cfg(not(windows))]
#[test]
fn light_browser_crawl_writes_warc_1_1_and_replays_offline() {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/".to_owned(),
        Route::html(
            "<!doctype html><html><head><title>Light Home</title></head>\
             <body><main><h1>Light Home</h1>\
             <p id=\"msg\">Before</p>\
             <a href=\"/page2\">Next</a>\
             <script>document.getElementById('msg').textContent = 'Rendered by light_browser';</script>\
             </main></body></html>",
        ),
    );
    routes.insert(
        "/page2".to_owned(),
        Route::html(
            "<!doctype html><html><head><title>Light Two</title></head>\
             <body><main><h1>Light Two</h1><p>Second light_browser page.</p></main></body></html>",
        ),
    );
    let site = LocalHttpSite::start(routes);
    let seed_url = site.url("/");
    let env = TestEnv::new();
    let cache = browser_cache_with_lightpanda(&env)
        .expect("Playwright's Chrome for Testing and the tests' Lightpanda are installed");
    let warc_dir = env.folder().join("warc-light-browser");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let live_settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "fetch": { "tier": "light_browser", "light_browser": true },
            "consent": { "handling": "off" },
            "warc": {
                "enabled": true,
                "content": "all",
                "compression": "gzip",
            },
        }),
    );

    let mut engine = attached_with(&env, None, |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    let (live_report, live_records) = run_code_free(
        &mut engine,
        "warc-light-live",
        &[seed(&seed_url)],
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert_eq!(live_records.len(), 2, "{live_records:?}");
    let live_tiers: Vec<String> = tiers(&env, "warc-light-live")
        .iter()
        .map(|entry| entry[1].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        live_tiers.iter().all(|t| t == "light_browser") && !live_tiers.is_empty(),
        "expected light_browser tier in provenance: {live_tiers:?}"
    );

    let response_uris = all_warc_response_uris(&warc_dir);
    for expected in ["/", "/page2"] {
        assert!(
            response_uris.iter().any(|u| u.ends_with(expected)),
            "light_browser WARC must archive `{expected}`; got {response_uris:?}"
        );
    }

    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
    });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-light-replay",
        &[seed(&seed_url)],
        &replay_settings,
        Some(&json!({
            "mode": "replay",
            "path": warc_dir.to_string_lossy(),
        })),
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "light_browser replay from WARC must finish cleanly: {replay_report}"
    );
    assert_no_recording_misses(&replay_report, "light_browser WARC replay");
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed light_browser crawl must commit the same Records"
    );
}

fn page_request_redirect_site() -> LocalHttpSite {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/".to_owned(),
        Route::html(
            "<!doctype html><html><head><title>PR Home</title><link rel=\"icon\" href=\"data:,\"></head>\
             <body><main><h1>PR Home</h1></main></body></html>",
        ),
    );
    routes.insert(
        "/api/redirect".to_owned(),
        Route {
            status: 303,
            reason: "See Other",
            headers: vec![("Location".to_owned(), "/api/final".to_owned())],
            body: Vec::new(),
        },
    );
    routes.insert(
        "/api/final".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: br#"{"done":true}"#.to_vec(),
        },
    );
    LocalHttpSite::start(routes)
}

fn handle_page_request_redirect(
    api_redirect_url: &str,
    inside: &mut HandlerCtx<'_>,
    handle: &Value,
) -> Value {
    // Base64 of `{"step":1}`.
    const POST_BODY_B64: &str = "eyJzdGVwIjoxfQ==";

    let page_id = handle["page_id"].clone();
    let req_reply = inside.call(
        "page.request",
        &json!({
            "page_id": page_id,
            "url": api_redirect_url,
            "method": "POST",
            "headers": { "Content-Type": "application/json" },
            "post_data": POST_BODY_B64,
        }),
    );
    let response = &req_reply["result"];
    assert_eq!(response["status"], json!(200), "{req_reply}");
    assert!(
        response["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/api/final")),
        "{req_reply}"
    );
    let body_reply = inside.call(
        "response.body",
        &json!({
            "page_id": page_id,
            "request_id": response["request_id"],
        }),
    );
    let path = body_reply["result"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("no body path: {body_reply}"));
    let body: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();

    let kept_reply = inside.call(
        "crawl_request.kept_responses",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
        }),
    );
    let kept_urls: Vec<String> = kept_reply["result"]["responses"]
        .as_array()
        .unwrap_or_else(|| panic!("kept_responses failed: {kept_reply}"))
        .iter()
        .map(|r| r["url"].as_str().unwrap_or_default().to_owned())
        .collect();

    inside.push(
        handle,
        "pages",
        &json!({
            "url": response["url"],
            "body": body,
            "kept_urls": kept_urls,
        }),
    );
    json!({ "result": {} })
}

fn assert_page_request_redirect_warc_hops(warc_dir: &Path) {
    let mut hop1_req = None;
    let mut hop1_resp = None;
    let mut hop2_req = None;
    let mut hop2_resp = None;
    for file in warc_files_in(warc_dir) {
        let bytes = std::fs::read(&file).expect("read WARC file");
        for record in warc::read(&Bytes::from(bytes), 100).expect("valid WARC 1.1") {
            let Some(uri) = record.target_uri() else {
                continue;
            };
            let payload = String::from_utf8_lossy(record.block()).into_owned();
            match (
                record.record_type(),
                uri.ends_with("/api/redirect"),
                uri.ends_with("/api/final"),
            ) {
                (RecordType::Request, true, _) => hop1_req = Some(payload),
                (RecordType::Response, true, _) => hop1_resp = Some(payload),
                (RecordType::Request, _, true) => hop2_req = Some(payload),
                (RecordType::Response, _, true) => hop2_resp = Some(payload),
                _ => {}
            }
        }
    }
    let hop1_req = hop1_req.expect("WARC must record hop 1 request (/api/redirect)");
    let hop1_resp = hop1_resp.expect("WARC must record hop 1 303 response (/api/redirect)");
    let hop2_req = hop2_req.expect("WARC must record hop 2 request (/api/final)");
    let hop2_resp = hop2_resp.expect("WARC must record hop 2 200 response (/api/final)");

    assert!(
        hop1_req.starts_with("POST /api/redirect"),
        "hop 1 request must be POST /api/redirect; got:\n{hop1_req}"
    );
    assert!(
        hop1_req.ends_with(r#"{"step":1}"#),
        "hop 1 request must carry original POST body; got:\n{hop1_req}"
    );
    assert!(
        hop1_resp.starts_with("HTTP/1.1 303"),
        "hop 1 response must be 303; got:\n{hop1_resp}"
    );
    assert!(
        hop2_req.starts_with("GET /api/final"),
        "hop 2 request after 303 redirect must be rewritten to GET /api/final; got:\n{hop2_req}"
    );
    assert!(
        !hop2_req.contains(r#"{"step":1}"#),
        "hop 2 GET request must not carry hop 1 POST body; got:\n{hop2_req}"
    );
    assert!(
        hop2_resp.starts_with("HTTP/1.1 200") && hop2_resp.ends_with(r#"{"done":true}"#),
        "hop 2 response must be 200 JSON; got:\n{hop2_resp}"
    );
}

/// A redirected `page.request` (`POST /api/redirect` -> `303 See Other` ->
/// `GET /api/final`) records each hop accurately in WARC 1.1 with its own
/// method, URL, and request body, does not leak into `KeptResponses`, and
/// replays offline with zero misses (ADRs 0105, 0110, 0122; #1037).
///
/// Covers: story:6-302, operation:page.request, setting:warc.enabled, setting:fetch.kept_responses.urls
#[test]
fn page_request_redirect_writes_each_hop_to_warc_without_leaking_to_kept_responses_and_replays_offline()
 {
    let site = page_request_redirect_site();
    let seed_url = site.url("/");
    let api_redirect_url = site.url("/api/redirect");
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-page-request-redirect");
    env.user_configuration(&warc_folder_toml(&warc_dir));

    let live_settings = crawl_settings(
        &LocalHttpSite::resolve_map(),
        &json!({
            "fetch": {
                "tier": "browser",
                "kept_responses": {
                    "urls": ["**/api/**"],
                },
            },
            "warc": {
                "enabled": true,
                "content": "all",
                "compression": "none",
            },
        }),
    );

    let mut handler = |inside: &mut HandlerCtx<'_>, handle: &Value| {
        handle_page_request_redirect(&api_redirect_url, inside, handle)
    };
    let mut engine = browser_attached(&env);
    let (live_report, live_records) = run_with_handler(
        &mut engine,
        "warc-pr-live",
        &[seed(&seed_url)],
        &json!({ "page": {} }),
        &live_settings,
        None,
        &mut handler,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert_eq!(live_records.len(), 1, "{live_records:?}");
    assert_eq!(live_records[0]["body"], json!({ "done": true }));
    assert_eq!(
        live_records[0]["kept_urls"],
        json!([]),
        "page.request hops must not leak into KeptResponses: {live_records:?}"
    );

    assert_page_request_redirect_warc_hops(&warc_dir);

    drop(site);

    let replay_settings = json!({
        "fetch": {
            "tier": "browser",
            "kept_responses": {
                "urls": ["**/api/**"],
            },
        },
        "politeness": { "domain": { "delay": 0 } },
    });
    let (replay_report, replay_records) = run_with_handler(
        &mut engine,
        "warc-pr-replay",
        &[seed(&seed_url)],
        &json!({ "page": {} }),
        &replay_settings,
        Some(&json!({
            "mode": "replay",
            "path": warc_dir.to_string_lossy(),
        })),
        &mut handler,
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "redirected page.request WARC replay must finish cleanly: {replay_report}"
    );
    assert_no_recording_misses(&replay_report, "redirected page.request WARC replay");
    assert_eq!(replay_records, live_records);
}
