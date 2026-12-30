//! Browser downloads kept with the Run and saved whole or not at all through
//! Collie's executable (spec #577, issue #3288; ADRs 0085 and 0116; pitfall
//! B22):
//! - Click-triggered downloads (`<a download>` and `Content-Disposition:
//!   attachment`) are kept content-addressed with the Run and recorded in
//!   `run_downloads`; `page.on("download")` delivers `page.download` carrying
//!   the Run-scoped `download_id`.
//! - Missed events are recovered via `run.downloads` with distinct stable IDs
//!   for identical names and URLs, honest states, sizes and SHA-256 digests.
//! - Hostile `Content-Disposition` filenames stage safely under `<guid>` and
//!   never escape the Run folder.
//! - Failed browser downloads raise `download_failed` without writing; bad
//!   destination paths raise `path_not_writable`; pre-replacement storage
//!   failures raise `file_write_failed` preserving prior content/absence;
//!   post-replacement directory sync failures raise `file_write_failed` on
//!   side `program` with `replaced: true` and `durability: "uncertain"`,
//!   complete bytes installed, zero rollbacks and zero repeated clicks.
//! - Downloads survive `page.close`, `session.close` (browser context closed),
//!   and `run.pause` + `run.resume` on a second machine, and are erased on
//!   `run.discard`.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests drive local HTTP fixtures and inspect saved files on the test thread"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests bind a loopback TcpListener as the local download origin"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::page::PageOpened;
use goodfetch_test_client::{Attached, DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{BROWSERS_PATH_VARIABLE, RuntimeFile, TestEnv, browser_cache, cli};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::daemon::{StopsTheDaemon, runtime_file, short_idle};
use crate::page::{BROWSER_DEADLINE, allow_private};
use crate::{COLLIE, daemon_hello};

const HOST: &str = "downloads-it.test";

/// Local HTTP server serving click-triggered downloads, hostile
/// `Content-Disposition` headers, and a truncated broken download while
/// counting exact GET hits per endpoint.
struct DownloadServer {
    addr: SocketAddr,
    same_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl DownloadServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let same_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_bg = Arc::clone(&same_hits);
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let mut first_line = String::new();
                        if reader.read_line(&mut first_line).is_err() {
                            continue;
                        }
                        let path = first_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_owned();
                        // Drain headers.
                        let mut line = String::new();
                        while reader.read_line(&mut line).is_ok() {
                            if line == "\r\n" || line == "\n" || line.is_empty() {
                                break;
                            }
                            line.clear();
                        }
                        match path.as_str() {
                            "/page" => {
                                let html = concat!(
                                    "<!doctype html><html><body>",
                                    "<a id=\"dl-same\" href=\"/same.csv\">Same</a>",
                                    "<a id=\"dl-hostile\" href=\"/hostile\">Hostile</a>",
                                    "<a id=\"dl-broken\" href=\"/broken\">Broken</a>",
                                    "</body></html>"
                                );
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    html.len(),
                                    html
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                            "/same.csv" => {
                                let hit = hits_bg.fetch_add(1, Ordering::AcqRel) + 1;
                                let body = format!("hit,payload\n{hit},download-bytes-{hit}\n");
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Disposition: attachment; filename=\"report.csv\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                            "/hostile" => {
                                let body = b"safe-despite-hostile-name\n";
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"../../escape.txt\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.write_all(body);
                            }
                            "/broken" => {
                                // Advertise 500 KiB and abruptly close after 64 bytes so
                                // Chromium starts the download and then cancels it on EOF.
                                let header = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"broken.bin\"\r\nContent-Length: 512000\r\nConnection: close\r\n\r\n";
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(&[b'x'; 64]);
                                let _ = stream.flush();
                                drop(stream);
                            }
                            _ => {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            same_hits,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{HOST}:{}{path}", self.addr.port())
    }

    fn same_hits(&self) -> usize {
        self.same_hits.load(Ordering::Acquire)
    }

    fn settings(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        let host = HOST.to_owned();
        allow_private(&mut settings, [&host]);
        settings.insert(
            "network".to_owned(),
            json!({ "resolve": { HOST: [self.addr.ip().to_string()] } }),
        );
        settings
    }
}

impl Drop for DownloadServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn hidden_in(folder: &Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default()
}

fn wait_for_download_event(engine: &mut Attached, listen_id: i64, click_id: i64) -> (Value, Value) {
    let mut clicked = None;
    let mut download_ev = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    while (clicked.is_none() || download_ev.is_none()) && Instant::now() < deadline {
        let msg = engine.next().expect("engine closed before download event");
        if msg.get("method").and_then(Value::as_str) == Some("$/events")
            && msg["params"]["id"] == json!(listen_id)
        {
            if let Some(events) = msg["params"]["events"].as_array() {
                for ev in events {
                    if ev["event"] == json!("page.download") {
                        download_ev = Some(ev["data"].clone());
                    }
                }
            }
            continue;
        }
        if msg.get("method").is_none() && msg["id"] == json!(click_id) {
            clicked = Some(msg);
        }
    }
    (
        clicked.expect("locator.click answer"),
        download_ev.expect("page.download event"),
    )
}

fn poll_downloads_settled(
    engine: &mut Attached,
    next_id: &mut i64,
    run_id: &str,
    expected_count: usize,
) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let id = *next_id;
        *next_id += 1;
        let listed = engine.ask(id, "run.downloads", &json!({ "run_id": run_id }));
        assert!(listed.get("result").is_some(), "{listed}");
        let rows = listed["result"]["downloads"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if rows.len() >= expected_count && rows.iter().all(|row| row["state"] != json!("active")) {
            return rows;
        }
        assert!(
            Instant::now() < deadline,
            "downloads did not settle in time: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Covers: `story:5-37`, `operation:page.on`, `event:page.download`,
/// `operation:run.downloads`, `operation:download.save_as`,
/// `error:download_failed`, `error:path_not_writable`, `error:file_write_failed`
#[test]
fn click_triggered_downloads_kept_with_run_recovered_and_saved_whole() {
    let env1 = TestEnv::new();
    let env2 = TestEnv::new();
    let cache = browser_cache(&env1).unwrap();
    let server = DownloadServer::start();
    let run_id = "it-downloads-3288";

    let mut engine = Attached::start_with(&env1, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    engine.send(&Hello::needing(Product::Collie).message());
    let _ = engine.next();

    let mut next_id: i64 = 1;
    let started = engine.ask(
        next_id,
        "run.start",
        &json!({ "run_id": run_id, "settings": server.settings() }),
    );
    next_id += 1;
    assert!(started.get("result").is_some(), "{started}");

    let opened_reply = engine.ask(next_id, "run.new_page", &json!({ "run_id": run_id }));
    next_id += 1;
    let page: PageOpened = serde_json::from_value(opened_reply["result"].clone())
        .unwrap_or_else(|err| panic!("{err}: {opened_reply}"));

    let went = engine.ask(
        next_id,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": server.url("/page") }),
    );
    next_id += 1;
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    // 1. Arm `page.on("download")` and trigger download #1 by click.
    let listen_id = next_id;
    next_id += 1;
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": listen_id,
        "method": "page.on",
        "params": { "page_id": page.page_id, "event": "download" },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": listen_id, "credits": 16 },
    }));
    let click1_id = next_id;
    next_id += 1;
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": click1_id,
        "method": "locator.click",
        "params": { "locator": { "page_id": page.page_id, "selector": "#dl-same" } },
    }));
    let (clicked1, dl1_ev) = wait_for_download_event(&mut engine, listen_id, click1_id);
    assert!(clicked1.get("result").is_some(), "{clicked1}");
    let dl1_id = dl1_ev["download_id"].as_str().unwrap().to_owned();
    assert_eq!(dl1_ev["page_id"], json!(page.page_id));
    assert_eq!(dl1_ev["suggested_filename"], json!("report.csv"));

    // Cancel listener to prove subsequent downloads are still recovered after missed events.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": listen_id },
    }));
    loop {
        let msg = engine.next().expect("cancel reply");
        if msg.get("method").is_none() && msg["id"] == json!(listen_id) {
            assert_eq!(msg["error"]["data"]["code"], json!("call_cancelled"));
            break;
        }
    }

    // 2. Trigger download #2 (same URL & name, different bytes), hostile filename (#3), and broken (#4).
    let mut click = |selector: &str| {
        let clicked = engine.ask(
            next_id,
            "locator.click",
            &json!({ "locator": { "page_id": page.page_id, "selector": selector } }),
        );
        next_id += 1;
        assert!(clicked.get("result").is_some(), "{selector}: {clicked}");
    };
    click("#dl-same");
    click("#dl-hostile");
    click("#dl-broken");

    let settled = poll_downloads_settled(&mut engine, &mut next_id, run_id, 4);
    let expected1 = b"hit,payload\n1,download-bytes-1\n";
    let expected2 = b"hit,payload\n2,download-bytes-2\n";
    let expected_hostile = b"safe-despite-hostile-name\n";

    // Paged recovery (`limit: 1`) preserves distinct IDs for identical URL/name.
    let p1 = engine.ask(
        next_id,
        "run.downloads",
        &json!({ "run_id": run_id, "limit": 1 }),
    );
    next_id += 1;
    let p2 = engine.ask(
        next_id,
        "run.downloads",
        &json!({
            "run_id": run_id,
            "after": p1["result"]["next"],
            "upper_bound": p1["result"]["upper_bound"],
            "limit": 1,
        }),
    );
    next_id += 1;
    let row1 = &p1["result"]["downloads"][0];
    let row2 = &p2["result"]["downloads"][0];
    assert_eq!(row1["download_id"], json!(dl1_id));
    assert_ne!(row1["download_id"], row2["download_id"]);
    assert_eq!(row1["url"], row2["url"]);
    assert_eq!(row1["suggested_filename"], row2["suggested_filename"]);
    assert_eq!(row1["sha256"], json!(sha256_hex(expected1)));
    assert_eq!(row2["sha256"], json!(sha256_hex(expected2)));
    let dl2_id = row2["download_id"].as_str().unwrap().to_owned();

    // Hostile download stayed inside Run folder and never wrote `escape.txt` outside.
    let hostile_row = settled
        .iter()
        .find(|row| row["url"].as_str().is_some_and(|u| u.ends_with("/hostile")))
        .expect("hostile download row");
    assert_eq!(hostile_row["state"], json!("complete"), "{hostile_row}");
    assert_eq!(hostile_row["sha256"], json!(sha256_hex(expected_hostile)));
    let run_folder = HomeLayout::of(env1.home()).run_folder(run_id);
    assert!(!run_folder.join("escape.txt").exists());
    assert!(!run_folder.join("downloads").join("escape.txt").exists());

    // Broken download failed and `saveAs` raises `download_failed` without writing.
    let broken_row = settled
        .iter()
        .find(|row| row["url"].as_str().is_some_and(|u| u.ends_with("/broken")))
        .expect("broken download row");
    assert_eq!(broken_row["state"], json!("failed"), "{broken_row}");
    assert!(broken_row.get("size").is_none());
    assert!(broken_row.get("sha256").is_none());
    let broken_dest = env1.folder().join("broken-out.bin");
    let broken_save = engine.ask(
        next_id,
        "download.save_as",
        &json!({
            "download_id": broken_row["download_id"],
            "path": broken_dest.display().to_string(),
        }),
    );
    next_id += 1;
    assert_eq!(
        broken_save["error"]["data"]["code"],
        json!("download_failed"),
        "{broken_save}"
    );
    assert_eq!(broken_save["error"]["data"]["retryable"], json!(false));
    assert!(!broken_dest.exists());

    // 3. Unwritable path raises `path_not_writable`.
    let dir_target = env1.folder().join("is-a-folder");
    std::fs::create_dir(&dir_target).unwrap();
    let bad_path = engine.ask(
        next_id,
        "download.save_as",
        &json!({ "download_id": dl1_id, "path": dir_target.display().to_string() }),
    );
    next_id += 1;
    assert_eq!(
        bad_path["error"]["data"]["code"],
        json!("path_not_writable"),
        "{bad_path}"
    );
    assert_eq!(bad_path["error"]["data"]["reason"], json!("is_a_directory"));

    // 3b. Pre-replacement transfer/storage failure raises `file_write_failed`
    //     and preserves prior destination content or absence with zero partial
    //     files and zero repeated origin clicks.
    {
        let hostile_id = hostile_row["download_id"].as_str().unwrap();
        let hostile_sha = hostile_row["sha256"].as_str().unwrap();
        let blob_path = run_folder.join("files").join(hostile_sha);
        let original_blob = std::fs::read(&blob_path).unwrap();
        let pre_dir = env1.folder().join("pre-replace-fail");
        std::fs::create_dir(&pre_dir).unwrap();
        let existing_dest = pre_dir.join("existing.bin");
        let absent_dest = pre_dir.join("absent.bin");
        std::fs::write(&existing_dest, b"prior-untouched").unwrap();

        // Corrupt the retained blob on disk to force pre-replacement failure.
        std::fs::write(&blob_path, b"corrupted").unwrap();
        let hits_before = server.same_hits();

        let fail_existing = engine.ask(
            next_id,
            "download.save_as",
            &json!({ "download_id": hostile_id, "path": existing_dest.display().to_string() }),
        );
        next_id += 1;
        assert_eq!(
            (
                &fail_existing["error"]["data"]["code"],
                &fail_existing["error"]["data"]["side"],
                fail_existing["error"]["data"].get("replaced"),
                fail_existing["error"]["data"].get("durability"),
            ),
            (&json!("file_write_failed"), &json!("engine"), None, None),
            "{fail_existing}"
        );
        assert_eq!(std::fs::read(&existing_dest).unwrap(), b"prior-untouched");

        let fail_absent = engine.ask(
            next_id,
            "download.save_as",
            &json!({ "download_id": hostile_id, "path": absent_dest.display().to_string() }),
        );
        next_id += 1;
        assert_eq!(
            (
                &fail_absent["error"]["data"]["code"],
                &fail_absent["error"]["data"]["side"],
                fail_absent["error"]["data"].get("replaced"),
                fail_absent["error"]["data"].get("durability"),
            ),
            (&json!("file_write_failed"), &json!("engine"), None, None),
            "{fail_absent}"
        );
        assert!(!absent_dest.exists());
        assert_eq!(hidden_in(&pre_dir), Vec::<String>::new());
        assert_eq!(server.same_hits(), hits_before);

        // Restore the retained blob so Checkpoint packing remains authentic.
        std::fs::write(&blob_path, original_blob).unwrap();
    }

    // 4. Post-replacement directory sync failure (Unix non-root): `file_write_failed`,
    //    side `program`, `replaced: true`, `durability: "uncertain"`, complete bytes,
    //    zero rollbacks, and zero repeated clicks/HTTP requests.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        struct RestorePermissions(std::path::PathBuf);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        if std::fs::metadata(env1.folder()).unwrap().uid() != 0 {
            let wo_dir = env1.folder().join("write-only-sync");
            std::fs::create_dir(&wo_dir).unwrap();
            let wo_dest = wo_dir.join("report.csv");
            std::fs::write(&wo_dest, b"prior-before-sync-fail").unwrap();
            std::fs::set_permissions(&wo_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
            let restore = RestorePermissions(wo_dir.clone());

            let hits_before = server.same_hits();
            let sync_fail = engine.ask(
                next_id,
                "download.save_as",
                &json!({ "download_id": dl1_id, "path": wo_dest.display().to_string() }),
            );
            next_id += 1;
            drop(restore);

            let data = &sync_fail["error"]["data"];
            assert_eq!(
                (
                    &data["code"],
                    &data["retryable"],
                    &data["side"],
                    &data["replaced"],
                    &data["durability"],
                ),
                (
                    &json!("file_write_failed"),
                    &json!(false),
                    &json!("program"),
                    &json!(true),
                    &json!("uncertain"),
                ),
                "{sync_fail}"
            );
            assert_eq!(std::fs::read(&wo_dest).unwrap(), expected1);
            assert_eq!(hidden_in(&wo_dir), Vec::<String>::new());
            assert_eq!(
                server.same_hits(),
                hits_before,
                "saveAs must never repeat clicks or origin requests"
            );
        }
    }

    // 5. Close Page AND Session (browser context closed); download still saves whole!
    let closed_page = engine.ask(next_id, "page.close", &json!({ "page_id": page.page_id }));
    next_id += 1;
    assert!(closed_page.get("result").is_some(), "{closed_page}");
    let closed_session = engine.ask(
        next_id,
        "session.close",
        &json!({ "session_id": page.session_id }),
    );
    next_id += 1;
    assert!(closed_session.get("result").is_some(), "{closed_session}");

    let after_close_path = env1.folder().join("after-close.csv");
    let saved_after_close = engine.ask(
        next_id,
        "download.save_as",
        &json!({ "download_id": dl2_id, "path": after_close_path.display().to_string() }),
    );
    next_id += 1;
    assert_eq!(
        saved_after_close["result"]["written"],
        json!(true),
        "{saved_after_close}"
    );
    assert_eq!(std::fs::read(&after_close_path).unwrap(), expected2);
    assert_eq!(server.same_hits(), 2);

    // 6. Pause (Checkpoint) on machine 1, then resume on machine 2 (fresh TestEnv).
    let paused = engine.ask(next_id, "run.pause", &json!({ "run_id": run_id }));
    assert!(paused.get("result").is_some(), "{paused}");
    let ckpt_location = paused["result"]["checkpoint"]["location"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = engine.finish();

    let mut engine2 = Attached::start_with(&env2, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    engine2.send(&Hello::needing(Product::Collie).message());
    let _ = engine2.next();
    let resumed = engine2.ask(
        1,
        "run.resume",
        &json!({ "run_id": run_id, "checkpoint": ckpt_location }),
    );
    assert!(resumed.get("result").is_some(), "{resumed}");

    let listed2 = engine2.ask(2, "run.downloads", &json!({ "run_id": run_id }));
    assert_eq!(
        listed2["result"]["downloads"].as_array().unwrap().len(),
        4,
        "{listed2}"
    );
    let m2_path1 = env2.folder().join("machine2-dl1.csv");
    let m2_path2 = env2.folder().join("machine2-dl2.csv");
    let m2_save1 = engine2.ask(
        3,
        "download.save_as",
        &json!({ "download_id": dl1_id, "path": m2_path1.display().to_string() }),
    );
    let m2_save2 = engine2.ask(
        4,
        "download.save_as",
        &json!({ "download_id": dl2_id, "path": m2_path2.display().to_string() }),
    );
    assert_eq!(m2_save1["result"]["written"], json!(true), "{m2_save1}");
    assert_eq!(m2_save2["result"]["written"], json!(true), "{m2_save2}");
    assert_eq!(std::fs::read(&m2_path1).unwrap(), expected1);
    assert_eq!(std::fs::read(&m2_path2).unwrap(), expected2);
    assert_eq!(server.same_hits(), 2);

    // 7. Finish and discard Run -> files erased and access revoked.
    let finished2 = engine2.ask(5, "run.finish", &json!({ "run_id": run_id }));
    assert!(finished2.get("result").is_some(), "{finished2}");
    let discarded = engine2.ask(6, "run.discard", &json!({ "run_id": run_id }));
    assert!(discarded.get("result").is_some(), "{discarded}");
    let after_discard = engine2.ask(7, "run.downloads", &json!({ "run_id": run_id }));
    assert_eq!(
        after_discard["error"]["data"]["code"],
        json!("run_not_found"),
        "{after_discard}"
    );
    let _ = engine2.finish();
}

/// Covers: `story:5-37`, `operation:page.on`, `event:page.download`,
/// `operation:run.downloads`, `operation:download.save_as`
#[test]
fn daemon_streams_click_triggered_download_under_credits_without_writing_path() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let server = DownloadServer::start();
    short_idle(&env, 60_000);
    let _stop = StopsTheDaemon::of(&env, COLLIE);
    let started_daemon = cli(&env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started_daemon.exit, Some(0), "{}", started_daemon.stderr);
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    let mut client = DaemonClient::connect_within(&found.endpoint, BROWSER_DEADLINE);
    let opened_hello = client.open(&daemon_hello(&found.token));
    assert!(opened_hello.get("result").is_some(), "{opened_hello}");

    let run_id = "it-daemon-dl-3288";
    let start = client.call(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": server.settings() }),
    );
    assert!(start.get("result").is_some(), "{start}");
    let opened = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let page: PageOpened = serde_json::from_value(opened["result"].clone()).unwrap();
    let went = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": server.url("/page") }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "page.on",
        "params": { "page_id": page.page_id, "event": "download" },
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": 4, "credits": 8 },
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "locator.click",
        "params": { "locator": { "page_id": page.page_id, "selector": "#dl-same" } },
    }));
    let mut clicked = false;
    let mut download_id = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    while (!clicked || download_id.is_none()) && Instant::now() < deadline {
        let msg = client.next().expect("daemon closed");
        if msg.get("method").and_then(Value::as_str) == Some("$/events")
            && msg["params"]["id"] == json!(4)
        {
            for ev in msg["params"]["events"].as_array().into_iter().flatten() {
                if ev["event"] == json!("page.download") {
                    download_id = ev["data"]["download_id"].as_str().map(str::to_owned);
                }
            }
        } else if msg.get("method").is_none() && msg["id"] == json!(5) {
            assert!(msg.get("result").is_some(), "{msg}");
            clicked = true;
        }
    }
    let download_id = download_id.expect("page.download event on daemon");

    // Request `download.save_as` with a path: Daemon writes nothing on its machine and streams chunks.
    let not_written_path = env.folder().join("daemon-must-not-write.csv");
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "download.save_as",
        "params": {
            "download_id": download_id,
            "path": not_written_path.display().to_string(),
        },
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": 6, "credits": 16 },
    }));
    let mut streamed = Vec::new();
    let saved = loop {
        let msg = client.next().expect("daemon stream message");
        if msg.get("method").and_then(Value::as_str) == Some("$/chunk")
            && msg["params"]["id"] == json!(6)
        {
            let bytes = BASE64
                .decode(msg["params"]["data"].as_str().unwrap().as_bytes())
                .unwrap();
            streamed.extend_from_slice(&bytes);
            client.send(&json!({
                "jsonrpc": "2.0",
                "method": "$/credit",
                "params": { "id": 6, "credits": 1 },
            }));
        } else if msg.get("method").is_none() && msg["id"] == json!(6) {
            break msg;
        }
    };

    let expected = b"hit,payload\n1,download-bytes-1\n";
    assert_eq!(saved["result"]["written"], json!(false), "{saved}");
    assert_eq!(saved["result"]["size"], json!(expected.len()));
    assert_eq!(saved["result"]["sha256"], json!(sha256_hex(expected)));
    assert_eq!(streamed, expected);
    assert!(!not_written_path.exists());

    let listed = client.call(7, "run.downloads", &json!({ "run_id": run_id }));
    assert_eq!(
        listed["result"]["downloads"][0]["download_id"],
        json!(download_id)
    );
    let _ = client.call(8, "run.finish", &json!({ "run_id": run_id }));
}
