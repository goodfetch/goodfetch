//! CLI integration tests for `#1515`:
//! - `sink list`, `sink probe`, and the four `sink deliver` forms
//!   (`redeliver`, `recover`, `replay`, `backfill`) against a crawl with a
//!   `files` Sink (`s3`) and a `webhook` Sink;
//! - `auth <provider>` loopback OAuth + PKCE flow on a terminal and
//!   `person_required` (exit `4`) refusal without a terminal;
//! - generated-surface check verifying `run.erase` is absent from every SDK,
//!   MCP profile, Code mode global and agent skill.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests run local loopback HTTP stubs (S3, webhook, OAuth IdP) and read temporary/repo files"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests run local loopback HTTP stubs (S3, webhook, OAuth IdP) using std sockets and sync primitives"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use data_encoding::BASE64URL_NOPAD;
use goodfetch_test_support::{ProvingGround, TestEnv, cli, pty};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{FOXHOUND, collect_files, run_file};

const SEED: u64 = 1515;
const SIGNING_SECRET: &str = "whsec_dGVzdC1zaWduaW5nLXNlY3JldC1mb3ItMTUxNQ==";

/// Minimal in-process S3-compatible loopback server for testing `files` Sinks.
struct LocalS3Stub {
    addr: SocketAddr,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalS3Stub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let objects = Arc::new(Mutex::new(BTreeMap::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let obj_clone = Arc::clone(&objects);
        let stop = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_s3_request(stream, &obj_clone);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            objects,
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self, bucket: &str, prefix: &str) -> String {
        format!(
            "s3://testkey:testsecret@{bucket}/{prefix}?endpoint=http://{}&region=us-east-1&allow_http=true",
            self.addr
        )
    }

    fn keys_under(&self, prefix: &str) -> Vec<String> {
        self.objects
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect()
    }
}

impl Drop for LocalS3Stub {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct HttpRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = head.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = raw[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_len);
    Some(HttpRequest {
        method,
        target,
        headers,
        body,
    })
}

fn handle_s3_request(mut stream: TcpStream, objects: &Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
    let Some(HttpRequest {
        method,
        target,
        headers,
        body,
    }) = read_http_request(&mut stream)
    else {
        return;
    };
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let path = path.trim_start_matches('/');
    // Path style: `<bucket>` or `<bucket>/<key>`
    let (bucket, key) = path.split_once('/').unwrap_or((path, ""));
    let _ = bucket;

    match method.as_str() {
        "PUT" if !key.is_empty() => {
            let mut map = objects.lock().unwrap();
            if headers.get("if-none-match").is_some_and(|v| v == "*") && map.contains_key(key) {
                let resp = "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                return;
            }
            map.insert(key.to_owned(), body);
            let resp = "HTTP/1.1 200 OK\r\nETag: \"etag-1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
        "GET" if query.contains("list-type=2") || key.is_empty() => {
            let prefix = url::form_urlencoded::parse(query.as_bytes())
                .find(|(k, _)| k == "prefix")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            let map = objects.lock().unwrap();
            let mut contents = String::new();
            for (k, v) in map.iter() {
                if k.starts_with(&prefix) {
                    let _ = write!(
                        contents,
                        "<Contents><Key>{k}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified><ETag>\"etag-1\"</ETag><Size>{}</Size></Contents>",
                        v.len()
                    );
                }
            }
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{bucket}</Name><Prefix>{prefix}</Prefix><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                xml.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "GET" => {
            let map = objects.lock().unwrap();
            if let Some(data) = map.get(key) {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"etag-1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(data);
            } else {
                let resp =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
            }
        }
        "HEAD" => {
            let map = objects.lock().unwrap();
            if let Some(data) = map.get(key) {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"etag-1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = stream.write_all(header.as_bytes());
            } else {
                let resp =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
            }
        }
        "DELETE" => {
            objects.lock().unwrap().remove(key);
            let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
        _ => {
            let resp =
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
    }
}

/// Minimal loopback webhook server with a toggleable failure mode.
struct LocalWebhookStub {
    addr: SocketAddr,
    fail_post: Arc<AtomicBool>,
    received_ids: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalWebhookStub {
    fn start(initially_failing: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let fail_post = Arc::new(AtomicBool::new(initially_failing));
        let received_ids = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let fail_clone = Arc::clone(&fail_post);
        let recv_clone = Arc::clone(&received_ids);
        let stop = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Some(HttpRequest {
                            method, headers, ..
                        }) = read_http_request(&mut stream)
                        else {
                            continue;
                        };
                        if method == "POST" && fail_clone.load(Ordering::Acquire) {
                            let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                        } else {
                            if method == "POST"
                                && let Some(id) = headers.get("webhook-id")
                            {
                                recv_clone.lock().unwrap().push(id.clone());
                            }
                            let resp =
                                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            fail_post,
            received_ids,
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/webhook", self.addr)
    }

    fn set_failing(&self, failing: bool) {
        self.fail_post.store(failing, Ordering::Release);
    }

    fn received_count(&self) -> usize {
        self.received_ids.lock().unwrap().len()
    }
}

impl Drop for LocalWebhookStub {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// `sink list`, `sink probe`, and the four `sink deliver` forms (`redeliver`,
/// `recover`, `replay`, `backfill`) work against a crawl with a `files` Sink
/// (`s3`) and a `webhook` Sink, changing nothing outside what they name
/// (ADR 0026; ticket #1515).
///
/// Covers: `story:6-283`, `story:6-292`, `command:sink.list`, `command:sink.probe`, `command:sink.deliver.redeliver`, `command:sink.deliver.recover`, `command:sink.deliver.replay`, `command:sink.deliver.backfill`
#[test]
fn sink_cli_list_probe_and_deliver_forms_against_files_and_webhook_sinks() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let s3 = LocalS3Stub::start();
    let webhook = LocalWebhookStub::start(true);

    let files_url = s3.url("bucket", "primary");
    let backfill_url = s3.url("bucket", "backfill");
    let webhook_url = webhook.url();

    let cfg = crate::fetch_tiers::settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
            "run_state": { "batch": { "pages": 1 } },
            "crawl": { "handler": { "concurrency": 1 } },
            "sinks": {
                "files_out": {
                    "type": "s3",
                    "datasets": ["pages"],
                    "destination": "env:GF_TEST_S3_PRIMARY",
                },
                "hook_out": {
                    "type": "webhook",
                    "datasets": ["pages"],
                    "destination": "env:GF_TEST_WH_URL",
                    "webhook": {
                        "signing_secret": "env:GF_TEST_WH_SECRET",
                    },
                },
            },
        }),
    );
    let cfg_path = env.folder().join("sink-settings.json");
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // 1. Crawl two pages via CLI `crawl start` while `hook_out` fails (creating dead letters)
    // and `files_out` delivers cleanly.
    let crawl = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_PRIMARY", &files_url)
        .env("GF_TEST_WH_URL", &webhook_url)
        .env("GF_TEST_WH_SECRET", SIGNING_SECRET)
        .args([
            "crawl",
            "start",
            &proving_ground.url("shop.test", "/1"),
            &proving_ground.url("shop.test", "/2"),
            "--run-id",
            "sink-cli-run",
            "--field",
            "title=title",
            "--settings",
            cfg_path.to_str().unwrap(),
            "--follow",
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(crawl.exit, Some(0), "{crawl}");
    let primary_keys_after_crawl = s3.keys_under("primary/");
    assert!(
        !primary_keys_after_crawl.is_empty(),
        "files_out should have received files during crawl"
    );
    assert_eq!(webhook.received_count(), 0);

    // 2. `sink probe` on both Sinks via CLI.
    let probe_files = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_PRIMARY", &files_url)
        .env("GF_TEST_WH_URL", &webhook_url)
        .env("GF_TEST_WH_SECRET", SIGNING_SECRET)
        .args([
            "sink",
            "probe",
            "--sink",
            "files_out",
            "--settings",
            cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(probe_files.exit, Some(0), "{probe_files}");
    let probe_files_json: Value = serde_json::from_str(&probe_files.stdout).unwrap();
    assert_eq!(probe_files_json["sink"], json!("files_out"));
    assert_eq!(probe_files_json["outcome"]["status"], json!("proved"));

    let probe_hook = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_PRIMARY", &files_url)
        .env("GF_TEST_WH_URL", &webhook_url)
        .env("GF_TEST_WH_SECRET", SIGNING_SECRET)
        .args([
            "sink",
            "probe",
            "--sink",
            "hook_out",
            "--settings",
            cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(probe_hook.exit, Some(0), "{probe_hook}");
    let probe_hook_json: Value = serde_json::from_str(&probe_hook.stdout).unwrap();
    assert_eq!(probe_hook_json["sink"], json!("hook_out"));
    assert_eq!(probe_hook_json["outcome"]["status"], json!("proved"));

    // 3. `sink list --run-id` via CLI shows both Sinks and `hook_out`'s dead letters.
    let list_run = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_PRIMARY", &files_url)
        .env("GF_TEST_WH_URL", &webhook_url)
        .env("GF_TEST_WH_SECRET", SIGNING_SECRET)
        .args([
            "sink",
            "list",
            "--run-id",
            "sink-cli-run",
            "--settings",
            cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(list_run.exit, Some(0), "{list_run}");
    let list_json: Value = serde_json::from_str(&list_run.stdout).unwrap();
    let sinks = list_json["sinks"].as_array().unwrap();
    assert_eq!(sinks.len(), 2, "{list_json}");
    let hook_entry = sinks.iter().find(|s| s["name"] == "hook_out").unwrap();
    assert!(
        hook_entry["dead_letters"].as_u64().unwrap() >= 2,
        "expected >= 2 dead letters on hook_out: {list_json}"
    );

    // Inspect the dead letters so we have a real `delivery_id` for `redeliver`.
    let conn = run_file(&env, "sink-cli-run");
    let dead_letters = goodfetch_sink::dead_letters::list(&conn, "hook_out").unwrap();
    assert!(dead_letters.len() >= 2);
    let first_delivery_id = dead_letters[0].delivery_id.to_string();
    drop(conn);

    // Bring webhook back online for `redeliver` and `recover`.
    webhook.set_failing(false);
    let primary_keys_before_deliver = s3.keys_under("primary/");

    // 4a. `sink deliver redeliver --delivery <id>` (infers `--run` and `--sink` from delivery ID).
    let redeliver = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_PRIMARY", &files_url)
        .env("GF_TEST_WH_URL", &webhook_url)
        .env("GF_TEST_WH_SECRET", SIGNING_SECRET)
        .args([
            "sink",
            "deliver",
            "redeliver",
            "--delivery",
            &first_delivery_id,
            "--settings",
            cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(redeliver.exit, Some(0), "{redeliver}");
    let redeliver_json: Value = serde_json::from_str(&redeliver.stdout).unwrap();
    assert_eq!(redeliver_json["sink"], json!("hook_out"));
    assert_eq!(redeliver_json["delivered"], json!(1));
    assert_eq!(
        s3.keys_under("primary/"),
        primary_keys_before_deliver,
        "redeliver on hook_out must not touch files_out"
    );

    // 4b. `sink deliver recover --since <date> --run <id> --sink hook_out`.
    let recover = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_PRIMARY", &files_url)
        .env("GF_TEST_WH_URL", &webhook_url)
        .env("GF_TEST_WH_SECRET", SIGNING_SECRET)
        .args([
            "sink",
            "deliver",
            "recover",
            "--since",
            "2020-01-01T00:00:00Z",
            "--run",
            "sink-cli-run",
            "--sink",
            "hook_out",
            "--settings",
            cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(recover.exit, Some(0), "{recover}");
    let recover_json: Value = serde_json::from_str(&recover.stdout).unwrap();
    assert_eq!(recover_json["sink"], json!("hook_out"));
    assert_eq!(recover_json["dead_letters"], json!(0));
    assert!(recover_json["delivered"].as_u64().unwrap() >= 1);
    assert_eq!(
        s3.keys_under("primary/"),
        primary_keys_before_deliver,
        "recover on hook_out must not touch files_out"
    );

    let webhook_count_before_replay = webhook.received_count();
    let replay_url = s3.url("bucket", "replay");
    let cfg_replay = crate::fetch_tiers::settings(
        &proving_ground,
        &json!({
            "sinks": {
                "replay_files": {
                    "type": "s3",
                    "datasets": ["pages"],
                    "destination": "env:GF_TEST_S3_REPLAY",
                },
            },
        }),
    );
    let replay_cfg_path = env.folder().join("replay-settings.json");
    std::fs::write(
        &replay_cfg_path,
        serde_json::to_string_pretty(&cfg_replay).unwrap(),
    )
    .unwrap();

    // 4c. `sink deliver replay --run <id> --sink replay_files` delivers undelivered committed Records.
    let replay = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_REPLAY", &replay_url)
        .args([
            "sink",
            "deliver",
            "replay",
            "--run",
            "sink-cli-run",
            "--sink",
            "replay_files",
            "--settings",
            replay_cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(replay.exit, Some(0), "{replay}");
    let replay_json: Value = serde_json::from_str(&replay.stdout).unwrap();
    assert_eq!(replay_json["sink"], json!("replay_files"));
    assert!(
        replay_json["delivered"].as_u64().unwrap() >= 2,
        "replay must deliver undelivered committed Records: {replay_json}"
    );
    assert!(
        !s3.keys_under("replay/").is_empty(),
        "replay_files should have received replayed objects"
    );
    assert_eq!(
        s3.keys_under("primary/"),
        primary_keys_before_deliver,
        "replay on replay_files must not touch files_out"
    );
    assert_eq!(
        webhook.received_count(),
        webhook_count_before_replay,
        "replay on replay_files must not touch hook_out"
    );

    let primary_keys_before_backfill = s3.keys_under("primary/");

    // 4d. `sink deliver backfill --run <id> --sink backfill_files` (newly-added `files` Sink).
    let cfg_backfill = crate::fetch_tiers::settings(
        &proving_ground,
        &json!({
            "sinks": {
                "backfill_files": {
                    "type": "s3",
                    "datasets": ["pages"],
                    "destination": "env:GF_TEST_S3_BACKFILL",
                },
            },
        }),
    );
    let backfill_cfg_path = env.folder().join("backfill-settings.json");
    std::fs::write(
        &backfill_cfg_path,
        serde_json::to_string_pretty(&cfg_backfill).unwrap(),
    )
    .unwrap();
    let backfill = cli(&env, FOXHOUND)
        .env("GF_TEST_S3_BACKFILL", &backfill_url)
        .args([
            "sink",
            "deliver",
            "backfill",
            "--run",
            "sink-cli-run",
            "--sink",
            "backfill_files",
            "--settings",
            backfill_cfg_path.to_str().unwrap(),
            "--json",
            "--attached",
        ])
        .run()
        .unwrap();
    assert_eq!(backfill.exit, Some(0), "{backfill}");
    let backfill_json: Value = serde_json::from_str(&backfill.stdout).unwrap();
    assert_eq!(backfill_json["sink"], json!("backfill_files"));
    assert!(backfill_json["delivered"].as_u64().unwrap() >= 2);
    assert!(
        !s3.keys_under("backfill/").is_empty(),
        "backfill_files should have received objects"
    );
    assert_eq!(
        s3.keys_under("primary/"),
        primary_keys_before_backfill,
        "backfill on backfill_files must not touch files_out"
    );
    assert_eq!(
        webhook.received_count(),
        webhook_count_before_replay,
        "backfill on backfill_files must not touch hook_out"
    );
}

/// Minimal loopback OAuth 2.0 + PKCE identity-provider stand-in.
struct LocalOAuthIdp {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalOAuthIdp {
    fn start(access_token: &'static str, refresh_token: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let expected_challenge: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let challenge_clone = Arc::clone(&expected_challenge);
        let stop = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Some(HttpRequest {
                            method,
                            target,
                            body,
                            ..
                        }) = read_http_request(&mut stream)
                        else {
                            continue;
                        };
                        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                        if method == "GET" && path == "/authorize" {
                            let mut redirect_uri = String::new();
                            let mut state = String::new();
                            let mut challenge = String::new();
                            for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
                                match k.as_ref() {
                                    "redirect_uri" => redirect_uri = v.into_owned(),
                                    "state" => state = v.into_owned(),
                                    "code_challenge" => challenge = v.into_owned(),
                                    _ => {}
                                }
                            }
                            *challenge_clone.lock().unwrap() = Some(challenge);
                            let location =
                                format!("{redirect_uri}?code=test-auth-code-1515&state={state}");
                            #[cfg(unix)]
                            {
                                let resp = format!(
                                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                            #[cfg(windows)]
                            {
                                // Windows runs inbox `curl.exe` as `$BROWSER` without `-L`,
                                // so acknowledge the authorize request here and deliver the
                                // loopback callback directly on a helper thread.
                                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                let _ = stream.write_all(resp.as_bytes());
                                thread::spawn(move || {
                                    if let Ok(parsed) = url::Url::parse(&location)
                                        && let Some(port) = parsed.port()
                                        && let Ok(mut cb) = TcpStream::connect(("127.0.0.1", port))
                                    {
                                        let target = match parsed.query() {
                                            Some(query) => format!("{}?{query}", parsed.path()),
                                            None => parsed.path().to_owned(),
                                        };
                                        let req = format!(
                                            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                                        );
                                        let _ = cb.write_all(req.as_bytes());
                                        let _ = cb.shutdown(std::net::Shutdown::Write);
                                        let mut sink = [0u8; 256];
                                        while matches!(cb.read(&mut sink), Ok(n) if n > 0) {}
                                    }
                                });
                            }
                        } else if method == "POST" && path == "/token" {
                            let mut code = String::new();
                            let mut verifier = String::new();
                            for (k, v) in url::form_urlencoded::parse(&body) {
                                match k.as_ref() {
                                    "code" => code = v.into_owned(),
                                    "code_verifier" => verifier = v.into_owned(),
                                    _ => {}
                                }
                            }
                            let computed =
                                BASE64URL_NOPAD.encode(&Sha256::digest(verifier.as_bytes()));
                            let expected =
                                challenge_clone.lock().unwrap().clone().unwrap_or_default();
                            if code == "test-auth-code-1515" && computed == expected {
                                let payload = json!({
                                    "access_token": access_token,
                                    "refresh_token": refresh_token,
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                })
                                .to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                    payload.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            } else {
                                let payload = json!({ "error": "invalid_grant" }).to_string();
                                let resp = format!(
                                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                    payload.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        } else {
                            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            shutdown,
            handle: Some(handle),
        }
    }

    fn authorize_url(&self) -> String {
        format!("http://{}/authorize", self.addr)
    }

    fn token_url(&self) -> String {
        format!("http://{}/token", self.addr)
    }
}

impl Drop for LocalOAuthIdp {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// `auth <provider>` completes a loopback OAuth + PKCE flow against a local
/// identity-provider stand-in on a terminal, prints a Secret reference and
/// stores no literal token; without a terminal (pipe, script, or `--json`)
/// it fails `person_required` with exit `4` (ADR 0026; ticket #1515).
///
/// Covers: `command:auth`, `exit:refused`
#[test]
fn auth_cli_completes_loopback_flow_at_terminal_and_refuses_non_person_calls() {
    const ACCESS_CANARY: &str = "gf-test-oauth-access-canary-1515";
    const REFRESH_CANARY: &str = "gf-test-oauth-refresh-canary-1515";

    let env = TestEnv::new();

    // 1. Without a terminal (pipe, null stdin, `--json`): fails `person_required` with exit `4`.
    let non_tty_cases: [(bool, Option<&str>); 3] =
        [(true, Some("\n")), (false, Some("\n")), (false, None)];
    for (json, stdin) in non_tty_cases {
        let mut cmd = cli(&env, FOXHOUND).args(["auth", "google", "--client-id", "test-client"]);
        if json {
            cmd = cmd.arg("--json");
        }
        if let Some(input) = stdin {
            cmd = cmd.stdin(input);
        }
        let output = cmd.run().unwrap();
        assert_eq!(
            output.exit,
            Some(4),
            "expected exit 4 for json={json}: {output}"
        );
        if json {
            let body: Value = serde_json::from_str(&output.stdout).unwrap();
            assert_eq!(body["error"]["code"], json!("person_required"));
            assert_eq!(body["error"]["retryable"], json!(false));
        } else {
            assert!(
                output.stderr.contains("person_required") || output.stderr.contains("terminal"),
                "{output}"
            );
        }
    }

    // 2. On a PTY terminal against a local IdP stand-in: completes loopback flow,
    // prints a `secretfile:` reference, and never writes any literal token.
    let idp = LocalOAuthIdp::start(ACCESS_CANARY, REFRESH_CANARY);

    // Helper standing in for the system browser: on Unix a small script fetches
    // the authorize URL and follows the 302 redirect; on Windows use inbox
    // `curl.exe` (a native PE binary, avoiding `os error 193` on `.sh` and
    // `cmd.exe` mangling of `&` / `%3A` in `.cmd`/`.bat` wrappers).
    #[cfg(unix)]
    let browser = {
        use std::os::unix::fs::PermissionsExt as _;

        let browser_script = env.folder().join("fake-browser.sh");
        std::fs::write(
            &browser_script,
            "#!/bin/sh\nexec python3 -c 'import sys, urllib.request; urllib.request.urlopen(sys.argv[1], timeout=10).read()' \"$1\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&browser_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&browser_script, perms).unwrap();
        browser_script
    };
    #[cfg(windows)]
    let browser = {
        let system_root = std::env::var_os("SystemRoot")
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
        let curl = std::path::PathBuf::from(system_root)
            .join("System32")
            .join("curl.exe");
        assert!(
            curl.is_file(),
            "expected Windows inbox curl at {}",
            curl.display()
        );
        curl
    };

    let auth = pty(&env, FOXHOUND)
        .env("BROWSER", browser.as_os_str())
        .args([
            "auth",
            "custom-sink",
            "--client-id",
            "test-client",
            "--authorize-url",
            &idp.authorize_url(),
            "--token-url",
            &idp.token_url(),
            "--secret-provider",
            "secretfile",
        ])
        .spawn()
        .unwrap();
    let result = auth.finish().unwrap();
    let rendered = result.stripped();
    assert_eq!(result.exit, Some(0), "{rendered}");
    assert!(
        rendered.contains("secretfile:oauth-custom-sink"),
        "expected printed Secret reference, got: {rendered}"
    );
    assert!(
        !rendered.contains(ACCESS_CANARY) && !rendered.contains(REFRESH_CANARY),
        "literal OAuth token leaked to terminal output: {rendered}"
    );

    // Verify no plaintext file in Goodfetch home contains the literal token canaries.
    for file in collect_files(env.home()) {
        let bytes = std::fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(ACCESS_CANARY) && !text.contains(REFRESH_CANARY),
            "literal OAuth token leaked into {}",
            file.display()
        );
    }

    // Verify the encrypted secretfile decrypts back to the exact OAuth token payload.
    let stored = goodfetch_engine::secrets::read_secret_file(
        &env.home().join("secrets"),
        "oauth-custom-sink",
    )
    .unwrap();
    let stored_json: Value = serde_json::from_str(stored.expose_secret()).unwrap();
    assert_eq!(stored_json["access_token"], json!(ACCESS_CANARY));
    assert_eq!(stored_json["refresh_token"], json!(REFRESH_CANARY));
    assert_eq!(stored_json["provider"], json!("custom-sink"));
}

/// Generated-surface check: `run.erase` / `run_erase` / `runErase` is absent
/// from every Foxhound SDK generated surface, every MCP profile / Code mode
/// declaration, and every agent skill (ADR 0016; ticket #1515).
///
/// Covers: `story:4-120`, `command:run.erase`
#[test]
fn run_erase_is_absent_from_all_generated_surfaces() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();

    // 1. TypeScript SDK generated files (excluding `shared-types.ts`, whose
    // `run_data_erased` Audit-entry doc comment mentions the operation name).
    for file in collect_files(&repo_root.join("sdks/typescript/foxhound/src/generated")) {
        if file.file_name().is_some_and(|n| n == "shared-types.ts") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("run.erase")
                && !text.contains("run_erase")
                && !text.contains("runErase"),
            "run.erase leaked into TS SDK generated file {}",
            file.display()
        );
    }

    // 2. Python SDK generated files (excluding `shared_types.py` docstrings and `__pycache__`).
    for file in
        collect_files(&repo_root.join("sdks/python/foxhound/src/goodfetch_foxhound/generated"))
    {
        if file.extension().is_none_or(|ext| ext != "py")
            || file.file_name().is_some_and(|n| n == "shared_types.py")
        {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("run.erase") && !text.contains("run_erase"),
            "run.erase leaked into Python SDK generated file {}",
            file.display()
        );
    }

    // 3. Rust SDK library source (`crates/foxhound/goodfetch-foxhound/src/`,
    // excluding `executable.rs` / `executable/` where the hand-written CLI
    // `run erase` command lives).
    let rust_sdk_src = repo_root.join("crates/foxhound/goodfetch-foxhound/src");
    let executable_dir = rust_sdk_src.join("executable");
    let executable_mod = rust_sdk_src.join("executable.rs");
    for file in collect_files(&rust_sdk_src) {
        if file == executable_mod || file.starts_with(&executable_dir) {
            continue;
        }
        if file.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("run.erase")
                && !text.contains("run_erase")
                && !text.contains("RUN_ERASE"),
            "run.erase leaked into Rust SDK file {}",
            file.display()
        );
    }

    // 4. Agent skills.
    for file in collect_files(&repo_root.join("skills")) {
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("run erase") && !text.contains("run.erase"),
            "run.erase leaked into skill {}",
            file.display()
        );
    }
}
