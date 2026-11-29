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
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use goodfetch_engine::warc::{self, RecordType};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_test_client::{Attached, DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    Canaries, MESSAGE_DEADLINE, Output, SecretKind, TestEnv, browser_cache, fill_filesystem,
    free_filesystem, inside_mount, tmpfs_mounted, tmpfs_mounted_home,
};
use rstest::rstest;
use serde_json::{Value, json};

use crate::frontier::seed_labels;
use crate::{FOXHOUND, attached, attached_with};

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
    env.user_configuration(&format!("warc.folder = \"{}\"\n", warc_dir.display()));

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

fn record_reply(url: &str) -> Value {
    json!({
        "result": {
            "records": [{
                "dataset": "pages",
                "data": { "url": url }
            }]
        }
    })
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
    env.user_configuration(&format!("warc.folder = \"{}\"\n", warc_dir.display()));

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
    let mut handle_run1 = |params: &Value| -> Option<Value> {
        let url = params["crawl_request"]["url"].as_str().unwrap_or_default();
        if url.ends_with("/p2") && !blocked_rollover {
            assert_eq!(warc_files_in(&warc_dir).len(), 1);
            std::fs::create_dir(&blocker).unwrap();
            blocked_rollover = true;
        }
        Some(record_reply(url))
    };
    let start1 = engine.call(
        "start-1",
        "crawl.start",
        &handler_start_params("warc-failed-write", &seeds, &run1_settings),
        &mut handle_run1,
    );
    assert_eq!(start1["result"]["started_as"], "new", "{start1}");
    let stopped = engine.call(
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
    let mut handle_run2 = |params: &Value| -> Option<Value> {
        Some(record_reply(
            params["crawl_request"]["url"].as_str().unwrap_or_default(),
        ))
    };
    let resumed_start = engine.call(
        "start-2",
        "crawl.start",
        &handler_start_params("warc-failed-write", &seeds, &run2_settings),
        &mut handle_run2,
    );
    assert_eq!(resumed_start["result"]["started_as"], "resumed");
    let resumed = engine.call(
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

fn drive_until_critical_stop(
    engine: &mut Attached,
    env: &TestEnv,
    pid: u32,
    critical_room: u64,
    mut pending_handles: Vec<Value>,
) -> (Value, PathBuf) {
    let mut filler = None;
    let mut held_p2: Option<(Value, String)> = None;
    let mut saw_critical = false;
    let send_reply = |engine: &mut Attached, req_id: Value, url: &str| {
        let mut msg = record_reply(url);
        msg["jsonrpc"] = json!("2.0");
        msg["id"] = req_id;
        engine.send(&msg);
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
                if let Some((req_id, url)) = held_p2.take() {
                    send_reply(engine, req_id, &url);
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
                .unwrap_or_default()
                .to_owned();
            if url.ends_with("/p2") && filler.is_none() {
                filler = Some(fill_filesystem(pid, env.home(), critical_room));
                held_p2 = Some((msg["id"].clone(), url));
            } else {
                send_reply(engine, msg["id"].clone(), &url);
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

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    for (path, label) in [("/p1", "Page 1"), ("/p2", "Page 2"), ("/p3", "Page 3")] {
        routes.insert(
            path.to_owned(),
            Route::html(&format!(
                "<!doctype html><html><body><h1>{label}</h1></body></html>"
            )),
        );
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

    let mut handle_resume = |params: &Value| -> Option<Value> {
        Some(record_reply(
            params["crawl_request"]["url"].as_str().unwrap_or_default(),
        ))
    };
    let resumed_start = engine.call("start-2", "crawl.start", &start_params, &mut handle_resume);
    assert_eq!(resumed_start["result"]["started_as"], "resumed");
    let resumed = engine.call(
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
    let mut handle = |params: &Value| -> Option<Value> {
        if params.get("hook").is_some() {
            Some(json!({
                "result": {
                    "secret_headers": {
                        "X-Auth-Canary": { "form": "value", "placeholder": "warc_canary" }
                    }
                }
            }))
        } else {
            Some(record_reply(
                params["crawl_request"]["url"].as_str().unwrap_or_default(),
            ))
        }
    };
    let started = engine.call(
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
    let report = engine.call(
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

/// Sends a minimal HTTP/1.1 GET request to the ops listener and returns
/// `(status_code, body)`.
fn ops_get(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(address).expect("connect to ops listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
    if let Some(token) = token {
        let _ = write!(req, "Authorization: Bearer {token}\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, body) = raw.split_once("\r\n\r\n").expect("HTTP header separator");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("HTTP status code");
    (status, body.to_owned())
}

/// Parses Prometheus text exposition lines for `goodfetch_storage_*` metrics
/// into `(metric_name, holds_label) -> value`.
fn scrape_storage_metrics(address: SocketAddr, token: &str) -> BTreeMap<(String, String), String> {
    let (status, body) = ops_get(address, "/metrics", Some(token));
    assert_eq!(status, 200, "GET /metrics failed: {body}");
    let mut out = BTreeMap::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((metric_and_labels, value)) = trimmed.rsplit_once(' ') else {
            continue;
        };
        let Some((name, rest)) = metric_and_labels.split_once('{') else {
            continue;
        };
        if !name.starts_with("goodfetch_storage_") {
            continue;
        }
        let Some(labels) = rest.strip_suffix('}') else {
            continue;
        };
        for pair in labels.split(',') {
            if let Some(quoted) = pair.trim().strip_prefix("holds=") {
                let holds = quoted.trim_matches('"').to_owned();
                out.insert((name.to_owned(), holds), value.to_owned());
            }
        }
    }
    out
}

/// Polls `/metrics` until `goodfetch_storage_level{holds="warc"}` equals
/// `expected_level`.
fn wait_warc_storage_level(
    address: SocketAddr,
    token: &str,
    expected_level: &str,
) -> BTreeMap<(String, String), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let metrics = scrape_storage_metrics(address, token);
        if metrics
            .get(&("goodfetch_storage_level".to_owned(), "warc".to_owned()))
            .map(String::as_str)
            == Some(expected_level)
        {
            return metrics;
        }
        assert!(
            Instant::now() < deadline,
            "goodfetch_storage_level{{holds=\"warc\"}} never reached {expected_level}: {metrics:#?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// A foreground Foxhound Daemon with its stdout JSON log lines read on a
/// background thread, terminated cleanly on drop.
struct OpsDaemon {
    process: goodfetch_test_support::Process,
    lines: mpsc::Receiver<String>,
    logged: Vec<Value>,
}

impl OpsDaemon {
    fn spawn(env: &TestEnv, mut command: std::process::Command) -> Self {
        command.env("GOODFETCH_BROWSERS_PATH", browser_cache(env).unwrap());
        let process = env.spawn(command.stderr(Stdio::null())).unwrap();
        let stdout = process.child().stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            process,
            lines: rx,
            logged: Vec::new(),
        }
    }

    fn wait_record(&mut self, message: &str) -> Value {
        if let Some(found) = self
            .logged
            .iter()
            .find(|fields| fields["message"].as_str() == Some(message))
        {
            return found.clone();
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(remaining).unwrap_or_else(|_| {
                panic!("daemon never logged `{message}`; saw: {:#?}", self.logged)
            });
            if let Ok(record) = serde_json::from_str::<Value>(&line) {
                let fields = record["fields"].clone();
                let matched = fields["message"].as_str() == Some(message);
                self.logged.push(fields.clone());
                if matched {
                    return fields;
                }
            }
        }
    }

    fn pid(&mut self) -> u32 {
        self.process.child().id()
    }
}

impl Drop for OpsDaemon {
    fn drop(&mut self) {
        let _ = self.process.child().kill();
        let _ = self.process.child().wait();
    }
}

/// Starts a Foxhound foreground Daemon with an ops listener and `warc.folder`
/// mounted on its own tmpfs of `size` bytes while home/run state stays on the
/// normal disk.
fn start_ops_daemon_with_warc_mount(
    env: &TestEnv,
    warc_dir: &Path,
    size: u64,
) -> (
    OpsDaemon,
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
    let mut daemon = OpsDaemon::spawn(env, command);
    let ops_addr: SocketAddr = daemon.wait_record("the ops listener serves")["address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let daemon_addr: SocketAddr = daemon.wait_record("the foreground Daemon serves")["endpoint"]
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

fn assert_storage_level(metrics: &BTreeMap<(String, String), String>, holds: &str, expected: &str) {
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
#[test]
fn warc_only_storage_critical_reports_holds_warc_while_readyz_follows_run_state() {
    const MIB: u64 = 1 << 20;
    const SIZE: u64 = 64 * MIB;
    const CRITICAL_ROOM: u64 = 10 * MIB;

    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-mount");
    let (mut daemon, ops_addr, ops_token, endpoint, daemon_token) =
        start_ops_daemon_with_warc_mount(&env, &warc_dir, SIZE);
    let pid = daemon.pid();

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

    let normal = wait_warc_storage_level(ops_addr, &ops_token, "0");
    assert_storage_level(&normal, "run_state", "0");
    assert!(normal.contains_key(&(
        "goodfetch_storage_available_bytes".to_owned(),
        "warc".to_owned()
    )));
    assert_eq!(ops_get(ops_addr, "/readyz", None).0, 200);

    let filler = fill_filesystem(pid, &warc_dir, CRITICAL_ROOM);
    let critical = wait_warc_storage_level(ops_addr, &ops_token, "2");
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
    let mut handle = |params: &Value| -> Option<Value> {
        Some(record_reply(
            params["crawl_request"]["url"].as_str().unwrap_or_default(),
        ))
    };
    let started = client.call_handling("start-1", "crawl.start", &start_params, &mut handle);
    assert_eq!(started["result"]["started_as"], "new", "{started}");
    let stopped = client.call_handling(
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
    wait_warc_storage_level(ops_addr, &ops_token, "0");

    let resumed = client.call_handling("start-2", "crawl.start", &start_params, &mut handle);
    assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
    let finished = client.call_handling(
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
}
