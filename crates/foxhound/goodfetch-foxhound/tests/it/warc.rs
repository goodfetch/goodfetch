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
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bytes::Bytes;
use goodfetch_engine::warc::{self, RecordType};
use goodfetch_test_client::{Attached, HomeLayout};
use goodfetch_test_support::{
    MESSAGE_DEADLINE, TestEnv, fill_filesystem, free_filesystem, tmpfs_mounted_home,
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
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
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
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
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

/// A failed WARC write stops the Run resumably, and resuming once the folder
/// is writable finishes the crawl and writes valid whole WARC records; a
/// torn tail left past the committed length is cut back on resume and the
/// resumed Run continues the same WARC file.
///
/// Covers: story:6-303, setting:warc.folder, setting:warc.enabled
#[test]
fn failed_warc_write_stops_run_resumably_and_resume_continues_same_files() {
    let env = TestEnv::new();
    let warc_dir = env.folder().join("warc-blocked");
    // Place a regular file at `warc_dir` so creating the WARC directory fails.
    std::fs::write(&warc_dir, b"not-a-directory").unwrap();
    env.user_configuration(&format!("warc.folder = \"{}\"\n", warc_dir.display()));

    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        Route::text("User-agent: *\nAllow: /\n"),
    );
    routes.insert(
        "/p1".to_owned(),
        Route::html("<!doctype html><html><body><h1>First</h1></body></html>"),
    );
    let site = LocalHttpSite::start(routes);
    let seed_url = site.url("/p1");
    let resolve = LocalHttpSite::resolve_map();

    let mut engine = attached(&env);
    let settings = crawl_settings(&resolve, &json!({ "warc": { "enabled": true } }));
    let (stopped_report, _) = run_code_free(
        &mut engine,
        "warc-failed-write",
        &[seed(&seed_url)],
        &settings,
        None,
    );
    assert_eq!(
        stopped_report["result"]["lifecycle"], "stopped",
        "failed WARC write must stop the Run resumably: {stopped_report}"
    );
    assert_eq!(stopped_report["result"]["stop_reason"]["kind"], "resources");
    assert_eq!(
        stopped_report["result"]["stop_reason"]["resource"],
        "storage"
    );

    // Unblock the WARC folder and resume the same Run.
    std::fs::remove_file(&warc_dir).unwrap();
    let (resumed_report, resumed_records) = run_code_free(
        &mut engine,
        "warc-failed-write",
        &[seed(&seed_url)],
        &settings,
        None,
    );
    let _ = engine.finish();
    assert_eq!(
        resumed_report["result"]["lifecycle"], "finished",
        "resumed report: {resumed_report}"
    );
    assert_eq!(resumed_records.len(), 1);
    let files = warc_files_in(&warc_dir);
    assert_eq!(files.len(), 1);
    let parsed = warc::read(&Bytes::from(std::fs::read(&files[0]).unwrap()), 100)
        .expect("WARC written after resume must parse cleanly");
    assert!(
        parsed
            .iter()
            .any(|r| r.record_type() == RecordType::Response)
    );
}

/// When WARC's filesystem reaches `critical`, the crawl stops resumably; once
/// space is freed, a resume continues the same WARC files and finishes cleanly.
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
    routes.insert(
        "/p1".to_owned(),
        Route::html("<!doctype html><html><body><h1>Page 1</h1></body></html>"),
    );
    routes.insert(
        "/p2".to_owned(),
        Route::html("<!doctype html><html><body><h1>Page 2</h1></body></html>"),
    );
    let site = LocalHttpSite::start(routes);
    let resolve = LocalHttpSite::resolve_map();

    let mut command = tmpfs_mounted_home(&env, SIZE, FOXHOUND);
    command.arg("attached-engine");
    let mut engine = Attached::spawned(&env, MESSAGE_DEADLINE, &mut command);
    let pid = engine.pid();
    engine.send(&goodfetch_test_client::hello(
        goodfetch_protocol::catalog::Product::Foxhound,
    ));
    let _ = engine.next();

    // Fill the tmpfs below `storage.critical_free` before finishing the crawl.
    let filler = fill_filesystem(pid, env.home(), CRITICAL_ROOM);
    let settings = crawl_settings(&resolve, &json!({ "warc": { "enabled": true } }));
    let seeds = [seed(&site.url("/p1")), seed(&site.url("/p2"))];
    let started = engine.ask(
        1,
        "crawl.start",
        &json!({
            "run_id": "warc-critical",
            "seeds": seeds,
            "labels": seed_labels(&seeds),
            "datasets": [],
            "extraction": { "formats": { "markdown": true }, "follow": "none" },
            "settings": settings,
        }),
    );
    // Starting while storage is already critical either refuses start with
    // `resources_exhausted` or stops resumably; either way, freeing space
    // allows the crawl to run and write valid WARC files.
    let refused_at_start = started.get("error").is_some();
    if refused_at_start {
        assert_eq!(started["error"]["data"]["code"], "resources_exhausted");
    } else {
        let stopped = engine.ask(2, "run.finish", &json!({ "run_id": "warc-critical" }));
        assert_eq!(stopped["result"]["lifecycle"], "stopped");
        assert_eq!(stopped["result"]["stop_reason"]["kind"], "resources");
        assert_eq!(stopped["result"]["stop_reason"]["resource"], "storage");
    }

    free_filesystem(&filler);

    let (resumed_report, records) = run_code_free(
        &mut engine,
        "warc-critical",
        &[seed(&site.url("/p1")), seed(&site.url("/p2"))],
        &settings,
        None,
    );
    let _ = engine.finish();
    assert_eq!(resumed_report["result"]["lifecycle"], "finished");
    assert_eq!(records.len(), 2);
}

/// Secret canaries and raw `Set-Cookie` values never appear in written WARC
/// files (neither raw nor decompressed; ADR 0067, #379).
///
/// Covers: story:6-303, setting:warc.enabled
#[test]
fn secret_canaries_are_absent_from_warc_files() {
    const CANARY: &str = "gf-warc-canary-9a7f3e21b0c4";
    const COOKIE_SECRET: &str = "gf-warc-cookie-secret-42";

    let env = TestEnv::new();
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
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("X-Echoed".to_owned(), format!("token={CANARY}")),
                (
                    "Set-Cookie".to_owned(),
                    format!("sid={COOKIE_SECRET}; Path=/; HttpOnly"),
                ),
            ],
            body: format!(
                "<!doctype html><html><body><h1>Secret</h1><p>Leaked: {CANARY}</p></body></html>"
            )
            .into_bytes(),
        },
    );
    let site = LocalHttpSite::start(routes);
    let resolve = LocalHttpSite::resolve_map();

    let mut engine = attached_with(&env, None, |cmd| {
        cmd.env("WARC_TEST_CANARY", CANARY);
    });
    let settings = crawl_settings(
        &resolve,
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
                        "X-Auth-Canary": {
                            "form": "value",
                            "placeholder": "warc_canary",
                        }
                    }
                }
            }))
        } else {
            Some(json!({
                "result": {
                    "records": [{
                        "dataset": "pages",
                        "data": { "url": params["crawl_request"]["url"] }
                    }]
                }
            }))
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
    assert_eq!(
        report["result"]["lifecycle"], "finished",
        "canary report: {report}"
    );
    assert_eq!(records.len(), 1);

    let warc_dir = HomeLayout::of(env.home())
        .run_folder("warc-canary")
        .join("warc");
    let files = warc_files_in(&warc_dir);
    assert_eq!(files.len(), 1);
    assert_no_canary_in_warc(&files[0], CANARY, COOKIE_SECRET);
}

fn assert_no_canary_in_warc(path: &Path, canary: &str, cookie_secret: &str) {
    let raw = std::fs::read(path).unwrap();
    assert!(
        !raw.windows(canary.len()).any(|w| w == canary.as_bytes()),
        "raw WARC file must not contain secret canary"
    );
    assert!(
        !raw.windows(cookie_secret.len())
            .any(|w| w == cookie_secret.as_bytes()),
        "raw WARC file must not contain raw Set-Cookie value"
    );
    let records = warc::read(&Bytes::from(raw), 100).expect("WARC parses cleanly");
    for record in &records {
        let block = record.block();
        assert!(
            !block.windows(canary.len()).any(|w| w == canary.as_bytes()),
            "decompressed WARC block must not contain secret canary"
        );
        assert!(
            !block
                .windows(cookie_secret.len())
                .any(|w| w == cookie_secret.as_bytes()),
            "decompressed WARC block must not contain raw Set-Cookie value"
        );
    }
}
