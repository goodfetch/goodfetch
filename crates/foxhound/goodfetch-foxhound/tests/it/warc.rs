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
use goodfetch_test_support::{Canaries, Output, ProvingGround, SecretKind, TestEnv};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{
    Foreground, MESSAGE_DEADLINE, StorageMetrics, browser_cache, fill_filesystem, free_filesystem,
    inside_mount, ops_get, tmpfs_mounted, tmpfs_mounted_home, wait_storage_metrics_at,
};
use rstest::rstest;
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
use crate::FOXHOUND;
use crate::frontier::seed_labels;
use crate::{attached, attached_with};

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
/// Covers: `story:6-303`, `setting:warc.enabled`, `setting:warc.compression`,
/// `setting:warc.folder`, `operation:crawl.start`, `operation:run.records`
#[rstest]
#[case::gzip("gzip", ".warc.gz")]
#[case::plain("none", ".warc")]
fn http_crawl_writes_warc_1_1_that_replays_to_the_same_records(
    #[case] compression: &str,
    #[case] expected_ext: &str,
) {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-out");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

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
/// Covers: `setting:warc.content`, `setting:warc.enabled`, `operation:crawl.start`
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
/// Covers: `setting:warc.max_file_size`, `setting:warc.enabled`,
/// `operation:crawl.start`, `operation:run.records`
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
/// Covers: `story:6-303`, `setting:warc.folder`, `setting:warc.enabled`, `setting:warc.compression`
#[test]
fn failed_warc_write_stops_run_resumably_and_resume_continues_same_files() {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-midcrawl");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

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
/// Covers: `story:6-303`, `setting:warc.enabled`, `setting:storage.critical_free`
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
/// Covers: `story:6-303`, `setting:warc.enabled`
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
         warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string()),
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
/// Covers: `story:13-214`, `setting:warc.folder`, `setting:warc.enabled`, `setting:storage.critical_free`, `setting:ops.address`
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

fn warc_response_uris(dir: &Path) -> (PathBuf, Vec<String>) {
    let files = warc_files_in(dir);
    assert_eq!(files.len(), 1, "expected 1 WARC file in {}", dir.display());
    let warc_path = files[0].clone();
    let raw = Bytes::from(std::fs::read(&warc_path).unwrap());
    let parsed = warc::read(&raw, 100).expect("browser WARC must parse as valid WARC 1.1");
    assert_eq!(parsed[0].record_type(), RecordType::Warcinfo);
    let uris = parsed
        .iter()
        .filter(|r| r.record_type() == RecordType::Response)
        .filter_map(|r| r.target_uri().map(str::to_owned))
        .collect();
    (warc_path, uris)
}

fn pictured_redirect_site() -> LocalHttpSite {
    const GIF_1X1: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert("/old".to_owned(), Route::redirect("/page"));
    routes.insert(
        "/page".to_owned(),
        Route::html(
            "<!doctype html><html><head><style>\
             @font-face { font-family: \"warcfont\"; src: url(\"/assets/face.woff2\") format(\"woff2\"); }\
             h1 { font-family: \"warcfont\"; }\
             </style></head><body><h1>Pictured</h1><img src=\"/assets/logo.gif\" alt=\"logo\" width=\"1\" height=\"1\"></body></html>",
        ),
    );
    routes.insert(
        "/assets/logo.gif".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "image/gif".to_owned())],
            body: GIF_1X1.to_vec(),
        },
    );
    routes.insert(
        "/assets/face.woff2".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "font/woff2".to_owned())],
            body: b"wOF2".to_vec(),
        },
    );
    LocalHttpSite::start(routes)
}

/// A browser-tier crawl with `warc.enabled: true` writes WARC 1.1 holding
/// documents and subresources (images, fonts, scripts) and replays from its
/// own WARC on the browser tier to visit the same pages and commit the exact
/// same Records with zero requests reaching the Proving ground (ADRs 0105,
/// 0122; spec #582, #1037).
///
/// Covers: `story:6-302`, `setting:warc.enabled`, `setting:warc.content`,
/// `setting:fetch.tier`, `operation:crawl.start`, `operation:run.records`
#[test]
fn browser_crawl_writes_warc_1_1_with_subresources_and_replays_with_zero_proving_ground_requests() {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-browser");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

    let proving_ground = ProvingGround::start(&env, 1037).expect("Proving ground starts");
    let seeds: Vec<Value> = ["/scroll/1", "/blog/1", "/pictured/1", "/products/1"]
        .into_iter()
        .map(|path| seed(&proving_ground.url("tiers.test", path)))
        .collect();

    let mut engine = crate::fetch_tiers::engine(&env);
    let live_settings = crate::fetch_tiers::settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "browser" },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "delay": 0 } },
            "crawl": { "retry": { "max": 0 } },
            "warc": { "enabled": true, "content": "all", "compression": "gzip" },
        }),
    );
    let (live_report, live_records) = run_code_free(
        &mut engine,
        "warc-browser-live",
        &seeds,
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert_eq!(live_records.len(), 4, "expected 4 live browser pages");

    let (warc_path, recorded_uris) = warc_response_uris(&warc_dir);
    for expected in [
        "/scroll/1",
        "/blog/1",
        "/pictured/1",
        "/products/1",
        "/images/1.gif",
    ] {
        assert!(
            recorded_uris.iter().any(|uri| uri.ends_with(expected)),
            "browser WARC must record {expected}; saw {recorded_uris:?}"
        );
    }
    assert!(
        recorded_uris.iter().any(|uri| uri.contains("/api/")),
        "browser WARC must record subresource API call for /scroll/1; saw {recorded_uris:?}"
    );

    let before_replay = proving_ground.received_requests().unwrap().every().count();
    assert!(
        before_replay > 0,
        "live crawl must have reached Proving ground"
    );

    let replay_settings = json!({
        "fetch": { "tier": "browser" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "warc": { "enabled": false },
    });
    let recording = json!({ "mode": "replay", "path": warc_path.display().to_string() });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-browser-replay",
        &seeds,
        &replay_settings,
        Some(&recording),
    );
    let _ = engine.finish();

    let after_replay = proving_ground.received_requests().unwrap().every().count();
    let _ = proving_ground.stop();

    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "{replay_report}"
    );
    assert_eq!(
        after_replay, before_replay,
        "replaying a browser-tier crawl from its WARC must send zero requests to the Proving ground"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed browser-tier crawl must commit the exact same Records as the live crawl"
    );
}

/// On the browser tier, `warc.content: all` includes images, fonts and
/// `robots.txt` (along with the document and its redirect hop), whereas
/// `warc.content: documents` archives only the document and its redirect hop
/// without images, fonts or `robots.txt` (ADRs 0105, 0122; spec #582, #1037).
///
/// Covers: `story:6-302`, `setting:warc.content`, `setting:warc.enabled`, `setting:fetch.tier`
#[test]
fn browser_warc_content_all_includes_images_and_fonts_while_documents_excludes_them() {
    let site = pictured_redirect_site();
    let resolve = LocalHttpSite::resolve_map();

    let run_content = |run_id: &str, content: &str| {
        let env = TestEnv::new();
        let mut engine = crate::fetch_tiers::engine(&env);
        let settings = json!({
            "fetch": { "tier": "browser" },
            "network": { "resolve": resolve },
            "egress": { "private_ranges": ["127.0.0.1/32"] },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": true },
            "crawl": { "retry": { "max": 0 } },
            "warc": { "enabled": true, "content": content, "compression": "none" },
        });
        let (report, _) = run_code_free(
            &mut engine,
            run_id,
            &[seed(&site.url("/old"))],
            &settings,
            None,
        );
        let _ = engine.finish();
        assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
        let (_, uris) =
            warc_response_uris(&HomeLayout::of(env.home()).run_folder(run_id).join("warc"));
        uris
    };

    let all_uris = run_content("warc-browser-all", "all");
    for expected in [
        "/robots.txt",
        "/old",
        "/page",
        "/assets/logo.gif",
        "/assets/face.woff2",
    ] {
        assert!(
            all_uris.iter().any(|u| u.ends_with(expected)),
            "warc.content=all on browser must include {expected}; got {all_uris:?}"
        );
    }

    let docs_uris = run_content("warc-browser-docs", "documents");
    for expected in ["/old", "/page"] {
        assert!(
            docs_uris.iter().any(|u| u.ends_with(expected)),
            "warc.content=documents on browser must include {expected}; got {docs_uris:?}"
        );
    }
    for excluded in ["/assets/logo.gif", "/assets/face.woff2", "/robots.txt"] {
        assert!(
            !docs_uris.iter().any(|u| u.ends_with(excluded)),
            "warc.content=documents on browser must exclude {excluded}; got {docs_uris:?}"
        );
    }
}

/// A `browser_fetch` crawl against a gzip-compressed HTTP server strips wire
/// `Content-Encoding` / `Content-Length` when recording decoded bodies into
/// WARC 1.1 so offline replay succeeds with identical Records (ADRs 0105,
/// 0122; spec #582, #1037).
///
/// Covers: `story:6-302`, `setting:warc.enabled`, `setting:fetch.tier`
#[test]
fn browser_fetch_gzip_crawl_writes_warc_1_1_and_replays_offline() {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-browser-fetch");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

    let html = "<!doctype html><html><body><h1>Gzipped Browser Fetch</h1><p>Hello decoded world.</p></body></html>";
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(html.as_bytes()).unwrap();
    let gzipped = encoder.finish().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/gzip".to_owned(),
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
            body: gzipped,
        },
    );
    let site = LocalHttpSite::start(routes);
    let target_url = site.url("/gzip");
    let resolve = LocalHttpSite::resolve_map();

    let mut engine = crate::fetch_tiers::engine(&env);
    let live_settings = json!({
        "fetch": { "tier": "browser_fetch" },
        "network": { "resolve": resolve },
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "warc": { "enabled": true, "content": "all", "compression": "gzip" },
    });
    let (live_report, live_records) = run_code_free(
        &mut engine,
        "warc-bf-live",
        &[seed(&target_url)],
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    assert_eq!(
        live_records.len(),
        1,
        "expected 1 live browser_fetch record"
    );
    assert!(
        live_records[0]["markdown"]
            .as_str()
            .unwrap_or_default()
            .contains("Gzipped Browser Fetch"),
        "expected decoded HTML content; got {:?}",
        live_records[0]
    );

    let (warc_path, uris) = warc_response_uris(&warc_dir);
    assert!(
        uris.iter().any(|u| u.ends_with("/gzip")),
        "browser_fetch WARC must contain /gzip; got {uris:?}"
    );

    // Drop the live server completely so replay proves zero live requests.
    drop(site);

    let replay_settings = json!({
        "fetch": { "tier": "browser_fetch" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "warc": { "enabled": false },
    });
    let recording = json!({ "mode": "replay", "path": warc_path.display().to_string() });
    let (replay_report, replay_records) = run_code_free(
        &mut engine,
        "warc-bf-replay",
        &[seed(&target_url)],
        &replay_settings,
        Some(&recording),
    );
    let _ = engine.finish();

    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "{replay_report}"
    );
    assert_eq!(
        canonical_pages(&replay_records),
        canonical_pages(&live_records),
        "replayed browser_fetch crawl must commit identical Records"
    );
}

fn scroll_api_handler(inside: &mut crate::frontier::Inside<'_>, handle: &Value) -> Value {
    let page_id = handle["page_id"].clone();
    let engine = inside.engine();
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "finished", "method": "page.wait_for_request_finished",
        "params": {
            "page_id": page_id,
            "url": { "kind": "regex", "pattern": r"/api/scroll/" },
            "timeout": 15_000,
        },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "reload", "method": "page.reload",
        "params": { "page_id": page_id },
    }));
    let mut replies = BTreeMap::new();
    while replies.len() < 2 {
        let reply = engine.next().unwrap();
        let id = reply["id"].as_str().unwrap_or_default().to_owned();
        replies.insert(id, reply);
    }
    let response = &replies["finished"]["result"]["response"];
    let read = inside.call(
        "response.body",
        &json!({ "page_id": page_id, "request_id": response["request_id"] }),
    );
    let path = read["result"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("{} {read}", handle["tier"]));
    let body: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let reply = inside.call(
        "crawl_request.push",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": "pages",
            "records": [{
                "url": handle["crawl_request"]["url"],
                "items": body["items"],
            }],
        }),
    );
    assert!(reply.get("result").is_some(), "{reply}");
    json!({ "result": {} })
}

/// A `discovered_api` crawl writes WARC 1.1 across both the initial browser
/// sample and the replayed API calls, and replays from its WARC with zero
/// requests reaching the Proving ground (ADRs 0105, 0122; spec #582, #1037).
///
/// Covers: `story:6-302`, `setting:warc.enabled`, `setting:fetch.tier`
#[test]
fn discovered_api_crawl_writes_warc_1_1_and_replays_with_zero_proving_ground_requests() {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-discovered-api");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

    let proving_ground = ProvingGround::start(&env, 1038).expect("Proving ground starts");
    let seeds: Vec<Value> = (1..=3)
        .map(|n| {
            json!({
                "url": proving_ground.url("tiers.test", &format!("/scroll/{n}")),
                "label": "scroll",
            })
        })
        .collect();

    let mut engine = crate::fetch_tiers::engine(&env);
    let live_settings = crate::fetch_tiers::settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "discovered_api" },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
            "crawl": { "retry": { "max": 0 } },
            "warc": { "enabled": true, "content": "all", "compression": "gzip" },
        }),
    );
    let live_report = crate::frontier::crawl_from(
        &mut engine,
        &json!({
            "run_id": "warc-api-live",
            "seeds": seeds,
            "labels": { "scroll": {} },
            "settings": live_settings,
        }),
        &mut scroll_api_handler,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    let live_records = read_records(&mut engine, "warc-api-live");
    assert_eq!(
        live_records.len(),
        3,
        "expected 3 live discovered_api records"
    );

    let (warc_path, recorded_uris) = warc_response_uris(&warc_dir);
    assert!(
        recorded_uris.iter().any(|u| u.contains("/api/scroll/")),
        "discovered_api WARC must contain /api/scroll/ calls; got {recorded_uris:?}"
    );

    let before_replay = proving_ground.received_requests().unwrap().every().count();
    assert!(before_replay > 0);

    let replay_report = crate::frontier::crawl_from(
        &mut engine,
        &json!({
            "run_id": "warc-api-replay",
            "seeds": seeds,
            "labels": { "scroll": {} },
            "settings": {
                "fetch": { "tier": "discovered_api" },
                "consent": { "handling": "off" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
                "warc": { "enabled": false },
            },
            "recording": { "mode": "replay", "path": warc_path.display().to_string() },
        }),
        &mut scroll_api_handler,
    );
    assert_eq!(
        replay_report["result"]["lifecycle"], "finished",
        "{replay_report}"
    );
    let replay_records = read_records(&mut engine, "warc-api-replay");
    let _ = engine.finish();

    let after_replay = proving_ground.received_requests().unwrap().every().count();
    let _ = proving_ground.stop();

    assert_eq!(
        after_replay, before_replay,
        "replaying discovered_api from its WARC must send zero requests to the Proving ground"
    );
    assert_eq!(
        replay_records, live_records,
        "replayed discovered_api crawl must commit identical Records"
    );
}

fn page_request_handler(
    api_url: &str,
    inside: &mut crate::frontier::Inside<'_>,
    handle: &Value,
) -> Value {
    let answer = inside.call(
        "page.request",
        &json!({ "page_id": handle["page_id"], "url": api_url }),
    );
    assert!(
        answer.get("result").is_some(),
        "page.request failed: {answer}"
    );
    let status = answer["result"]["status"].clone();
    let read = inside.call(
        "response.body",
        &json!({ "page_id": handle["page_id"], "request_id": answer["result"]["request_id"] }),
    );
    let body_path = read["result"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("response.body failed: {read}"));
    let body = std::fs::read_to_string(body_path).unwrap();
    let reply = inside.call(
        "crawl_request.push",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": "pages",
            "records": [{
                "url": handle["crawl_request"]["url"],
                "api_status": status,
                "api_body": body,
            }],
        }),
    );
    assert!(reply.get("result").is_some(), "{reply}");
    json!({ "result": {} })
}

fn run_browser_page_request_crawl(
    engine: &mut Attached,
    run_id: &str,
    page_url: &str,
    api_url: &str,
    settings: &Value,
    recording: Option<&Value>,
) -> Vec<Value> {
    let mut params = json!({
        "run_id": run_id,
        "seeds": [seed(page_url)],
        "labels": { "page": {} },
        "settings": settings,
    });
    if let Some(rec) = recording {
        params["recording"] = rec.clone();
    }
    let report = crate::frontier::crawl_from(engine, &params, &mut |inside, handle| {
        page_request_handler(api_url, inside, handle)
    });
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    read_records(engine, run_id)
}

/// On the browser tier, a handler's `page.request` call is archived into WARC
/// 1.1 under `warc.content: all` (and excluded under `warc.content: documents`)
/// so offline replay answers `page.request` without `response_not_recorded`
/// (ADRs 0105, 0122; spec #582, #1037).
///
/// Covers: `story:6-302`, `setting:warc.enabled`, `setting:warc.content`,
/// `setting:fetch.tier`, `operation:page.request`
#[test]
fn browser_page_request_is_archived_under_warc_content_all_and_replays_offline() {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/page".to_owned(),
        Route::html("<!doctype html><html><body><h1>Page</h1></body></html>"),
    );
    routes.insert(
        "/api/extra".to_owned(),
        Route {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: br#"{"secret_free":"hello-page-request"}"#.to_vec(),
        },
    );
    let site = LocalHttpSite::start(routes);
    let page_url = site.url("/page");
    let api_url = site.url("/api/extra");
    let resolve = LocalHttpSite::resolve_map();

    // 1. Under `warc.content: documents`, `page.request` is excluded from WARC.
    let docs_env = TestEnv::new();
    let mut docs_engine = crate::fetch_tiers::engine(&docs_env);
    let _ = run_browser_page_request_crawl(
        &mut docs_engine,
        "warc-pr-docs",
        &page_url,
        &api_url,
        &json!({
            "fetch": { "tier": "browser" },
            "network": { "resolve": resolve },
            "egress": { "private_ranges": ["127.0.0.1/32"] },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "delay": 0 } },
            "crawl": { "retry": { "max": 0 } },
            "warc": { "enabled": true, "content": "documents", "compression": "none" },
        }),
        None,
    );
    let _ = docs_engine.finish();
    let (_, docs_uris) = warc_response_uris(
        &HomeLayout::of(docs_env.home())
            .run_folder("warc-pr-docs")
            .join("warc"),
    );
    assert!(
        !docs_uris.iter().any(|u| u.ends_with("/api/extra")),
        "warc.content=documents must exclude browser page.request; got {docs_uris:?}"
    );

    // 2. Under `warc.content: all`, `page.request` is archived and replays offline.
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-page-request");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

    let mut engine = crate::fetch_tiers::engine(&env);
    let live_records = run_browser_page_request_crawl(
        &mut engine,
        "warc-pr-live",
        &page_url,
        &api_url,
        &json!({
            "fetch": { "tier": "browser" },
            "network": { "resolve": resolve },
            "egress": { "private_ranges": ["127.0.0.1/32"] },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "delay": 0 } },
            "crawl": { "retry": { "max": 0 } },
            "warc": { "enabled": true, "content": "all", "compression": "gzip" },
        }),
        None,
    );
    assert_eq!(live_records.len(), 1);

    let (warc_path, all_uris) = warc_response_uris(&warc_dir);
    assert!(
        all_uris.iter().any(|u| u.ends_with("/api/extra")),
        "warc.content=all must archive browser page.request; got {all_uris:?}"
    );

    // Drop the live server completely so replay proves offline playback.
    drop(site);

    let replay_records = run_browser_page_request_crawl(
        &mut engine,
        "warc-pr-replay",
        &page_url,
        &api_url,
        &json!({
            "fetch": { "tier": "browser" },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "delay": 0 } },
            "crawl": { "retry": { "max": 0 } },
            "warc": { "enabled": false },
        }),
        Some(&json!({ "mode": "replay", "path": warc_path.display().to_string() })),
    );
    let _ = engine.finish();

    assert_eq!(
        replay_records, live_records,
        "replayed browser page.request must commit identical Records without response_not_recorded"
    );
}

/// Records a live short-`Content-Length` cut, valid empty body, and complete
/// page via `Response recording` (`mode: "record"`), confirms
/// `WARC-Truncated: disconnect`, then replays both the recorded WARC and a
/// revisit/cut-then-complete archive while asserting `origin_hits == 0` (#4915).
#[test]
fn response_recording_preserves_live_cut_revisits_empty_and_order_with_zero_origin_hits() {
    use std::sync::atomic::AtomicUsize;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let stop_flag = Arc::clone(&stop);
    let hits_ref = Arc::clone(&origin_hits);
    let server = thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            hits_ref.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let raw: Vec<u8> = match path {
                "/robots.txt" => b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 24\r\nConnection: close\r\n\r\nUser-agent: *\nAllow: /\n\n".to_vec(),
                "/cut" => b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 500\r\nConnection: close\r\n\r\n<html>partial".to_vec(),
                "/empty" => b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/whole" => {
                    let body = b"<html><body><h1>Whole</h1></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        std::str::from_utf8(body).unwrap()
                    )
                    .into_bytes()
                }
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            };
            let _ = stream.write_all(&raw);
            let _ = stream.flush();
        }
    });

    let url = |path: &str| format!("http://warc.test:{port}{path}");
    let resolve = LocalHttpSite::resolve_map();

    let env = TestEnv::new();
    let recorded_warc = env.folder().join("recorded-cut.warc.gz");
    let mut engine = attached(&env);

    // 1. Live record Run: captures /cut (short Content-Length), /empty, and /whole.
    let record_settings = crawl_settings(&resolve, &json!({ "crawl": { "retry": { "max": 0 } } }));
    let (_record_report, record_pages) = run_code_free(
        &mut engine,
        "rec-cut-live",
        &[
            seed(&url("/cut")),
            seed(&url("/empty")),
            seed(&url("/whole")),
        ],
        &record_settings,
        Some(&json!({ "mode": "record", "path": recorded_warc.display().to_string() })),
    );
    assert!(
        origin_hits.load(Ordering::SeqCst) > 0,
        "live record run must reach the origin"
    );
    assert!(
        !record_pages
            .iter()
            .any(|rec| rec["url"].as_str() == Some(url("/cut").as_str())),
        "live cut must never commit a dataset record: {record_pages:?}"
    );

    // Verify WARC-Truncated: disconnect on /cut and absence on /empty and /whole.
    let warc_bytes = Bytes::from(std::fs::read(&recorded_warc).expect("recorded WARC must exist"));
    let parsed = warc::read(&warc_bytes, 100).expect("recorded WARC parses as WARC 1.1");
    let cut_record = parsed
        .iter()
        .find(|r| {
            r.record_type() == RecordType::Response && r.target_uri() == Some(url("/cut").as_str())
        })
        .expect("recorded WARC must contain /cut response");
    assert_eq!(
        cut_record.header("WARC-Truncated"),
        Some("disconnect"),
        "live cut must be recorded with WARC-Truncated: disconnect"
    );
    let empty_record = parsed
        .iter()
        .find(|r| {
            r.record_type() == RecordType::Response
                && r.target_uri() == Some(url("/empty").as_str())
        })
        .expect("recorded WARC must contain /empty response");
    assert_eq!(
        empty_record.header("WARC-Truncated"),
        None,
        "valid empty response must not be marked truncated"
    );

    // 2. Replay the recorded WARC with origin still running: assert origin_hits == 0,
    // /cut fails with response_truncated, /missing fails with response_not_recorded,
    // and /empty + /whole succeed.
    origin_hits.store(0, Ordering::SeqCst);
    let replay_settings = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
    });
    let (_replay_report, replay_pages) = run_code_free(
        &mut engine,
        "rec-cut-replay",
        &[
            seed(&url("/cut")),
            seed(&url("/empty")),
            seed(&url("/whole")),
            seed(&url("/missing")),
        ],
        &replay_settings,
        Some(&json!({ "mode": "replay", "path": recorded_warc.display().to_string() })),
    );
    assert_eq!(
        origin_hits.load(Ordering::SeqCst),
        0,
        "replay must never contact the origin"
    );
    let replay_outcomes = engine.call(
        "outcomes-1",
        "run.outcomes",
        &json!({ "run_id": "rec-cut-replay" }),
        &mut |_| None,
    );
    let outcomes_by_url: BTreeMap<String, Value> = replay_outcomes["result"]["outcomes"]
        .as_array()
        .expect("outcomes array")
        .iter()
        .map(|o| (o["request"]["url"].as_str().unwrap().to_owned(), o.clone()))
        .collect();
    assert_eq!(outcomes_by_url[&url("/cut")]["kind"], "failed");
    assert_eq!(
        outcomes_by_url[&url("/cut")]["error"]["code"],
        "response_truncated"
    );
    assert_eq!(
        outcomes_by_url[&url("/cut")]["error"]["details"]["expected"],
        500
    );
    assert_eq!(outcomes_by_url[&url("/missing")]["kind"], "failed");
    assert_eq!(
        outcomes_by_url[&url("/missing")]["error"]["code"],
        "response_not_recorded"
    );
    assert_eq!(outcomes_by_url[&url("/empty")]["kind"], "succeeded");
    assert_eq!(outcomes_by_url[&url("/whole")]["kind"], "succeeded");
    assert!(
        !replay_pages
            .iter()
            .any(|rec| rec["url"].as_str() == Some(url("/cut").as_str())),
        "replayed cut must never deliver partial content to dataset"
    );

    // 3. Replay crafted WARC with cut revisits (both profiles) + cut-then-complete order.
    let warc_record = |headers: &[(&str, &str)], payload: &[u8]| -> Vec<u8> {
        let mut out = String::from("WARC/1.1\r\n");
        for (name, value) in headers {
            let _ = write!(out, "{name}: {value}\r\n");
        }
        let _ = write!(out, "Content-Length: {}\r\n\r\n", payload.len());
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(b"\r\n\r\n");
        bytes
    };
    let mut crafted = Vec::new();
    crafted.extend(warc_record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:robots>"),
            ("WARC-Target-URI", &url("/robots.txt")),
            ("WARC-Date", "2026-12-15T12:00:00Z"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 23\r\n\r\nUser-agent: *\nAllow: /\n",
    ));
    crafted.extend(warc_record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:cut-orig>"),
            ("WARC-Target-URI", &url("/cut-orig")),
            ("WARC-Date", "2026-12-15T12:00:01Z"),
            ("WARC-Truncated", "disconnect"),
            ("WARC-Payload-Digest", "sha1:CUTPAYLOAD"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 500\r\nETag: \"e1\"\r\n\r\n<html>half",
    ));
    crafted.extend(warc_record(
        &[
            ("WARC-Type", "revisit"),
            ("WARC-Record-ID", "<urn:uuid:rev-digest>"),
            ("WARC-Target-URI", &url("/revisit-digest")),
            ("WARC-Date", "2026-12-15T12:00:02Z"),
            ("WARC-Payload-Digest", "sha1:CUTPAYLOAD"),
            (
                "WARC-Profile",
                "http://netpreserve.org/warc/1.1/revisit/identical-payload-digest",
            ),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n",
    ));
    crafted.extend(warc_record(
        &[
            ("WARC-Type", "revisit"),
            ("WARC-Record-ID", "<urn:uuid:rev-304>"),
            ("WARC-Target-URI", &url("/revisit-304")),
            ("WARC-Date", "2026-12-15T12:00:03Z"),
            ("WARC-Refers-To", "<urn:uuid:cut-orig>"),
            (
                "WARC-Profile",
                "http://netpreserve.org/warc/1.1/revisit/server-not-modified",
            ),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 304 Not Modified\r\nETag: \"e2\"\r\n\r\n",
    ));
    crafted.extend(warc_record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:seq-1>"),
            ("WARC-Target-URI", &url("/cut-then-ok")),
            ("WARC-Date", "2026-12-15T12:00:04Z"),
            ("WARC-Truncated", "disconnect"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 500\r\n\r\n<html>half",
    ));
    let recovered_body = b"<html><body><h1>Recovered</h1></body></html>";
    let recovered_http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
        recovered_body.len(),
        std::str::from_utf8(recovered_body).unwrap()
    );
    crafted.extend(warc_record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:seq-2>"),
            ("WARC-Target-URI", &url("/cut-then-ok")),
            ("WARC-Date", "2026-12-15T12:00:05Z"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        recovered_http.as_bytes(),
    ));
    let crafted_warc = env.folder().join("crafted-revisits.warc");
    std::fs::write(&crafted_warc, &crafted).unwrap();

    let retry_replay_settings = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 1 } },
    });
    let (_crafted_report, _crafted_pages) = run_code_free(
        &mut engine,
        "rec-revisit-replay",
        &[
            seed(&url("/revisit-digest")),
            seed(&url("/revisit-304")),
            seed(&url("/cut-then-ok")),
        ],
        &retry_replay_settings,
        Some(&json!({ "mode": "replay", "path": crafted_warc.display().to_string() })),
    );
    assert_eq!(
        origin_hits.load(Ordering::SeqCst),
        0,
        "revisit & cut-then-complete replay must send zero origin requests"
    );
    let crafted_outcomes = engine.call(
        "outcomes-2",
        "run.outcomes",
        &json!({ "run_id": "rec-revisit-replay" }),
        &mut |_| None,
    );
    let by_url: BTreeMap<String, Value> = crafted_outcomes["result"]["outcomes"]
        .as_array()
        .expect("outcomes array")
        .iter()
        .map(|o| (o["request"]["url"].as_str().unwrap().to_owned(), o.clone()))
        .collect();
    let assert_cut_revisit = |rev: &str| {
        assert_eq!(by_url[rev]["kind"], "failed", "{rev}: {}", by_url[rev]);
        assert_eq!(by_url[rev]["error"]["code"], "response_truncated");
        assert_eq!(by_url[rev]["error"]["details"]["received"], 10);
        assert_eq!(by_url[rev]["error"]["details"]["expected"], 500);
    };
    assert_cut_revisit(&url("/revisit-digest"));
    assert_cut_revisit(&url("/revisit-304"));
    let ordered = &by_url[&url("/cut-then-ok")];
    assert_eq!(ordered["kind"], "succeeded", "{ordered}");
    let prior_errors = ordered["errors"].as_array().expect("errors array");
    assert_eq!(
        prior_errors.len(),
        1,
        "attempt 1 must fail with response_truncated before attempt 2 succeeds: {ordered}"
    );
    assert_eq!(prior_errors[0]["code"], "response_truncated");

    let _ = engine.finish();
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(format!("127.0.0.1:{port}"));
    let _ = server.join();
}
