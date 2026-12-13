//! Byte-triggered Run-state batch visibility, staging boundaries, trigger
//! matrix, and memory-pressure/budget eviction through the public crawl
//! interface (spec #4746, ticket #4780; ADR 0142).
#![expect(
    clippy::disallowed_methods,
    reason = "tests use loopback TCP, synthetic /proc files, and independent read-only SQLite inspection outside any Shared path (ADR 0140)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests use a loopback HTTP server and atomic shutdown flag on no loom path"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::governor::System;
use goodfetch_engine::metrics::{METER, Metrics};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::{CountingVfs, TestEnv};
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use rstest::rstest;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::{
    Reply, crawl_on, default_dependencies, dependencies, engine_with, page_of, run_folder,
};

/// Exact byte length of the first Record's serialized JSON `data` required by
/// #4780 ("a first 19,654-byte Record").
const FIRST_RECORD_BYTES: usize = 19_654;

const MIB: u64 = 1 << 20;

/// Builds a JSON object whose compact `serde_json::to_string` encoding is
/// exactly `exact_bytes` UTF-8 bytes long.
fn record_of_exact_bytes(tag: &str, exact_bytes: usize) -> Value {
    let skeleton = json!({ "page": tag, "body": "" });
    let overhead = serde_json::to_string(&skeleton).unwrap().len();
    assert!(exact_bytes >= overhead);
    let value = json!({ "page": tag, "body": "a".repeat(exact_bytes - overhead) });
    assert_eq!(serde_json::to_string(&value).unwrap().len(), exact_bytes);
    value
}

/// Two-page loopback HTTP server serving `/root` immediately and holding
/// `/leaf` until `release` is sent.
struct LoopbackTwoPage {
    port: u16,
    leaf_arrived: mpsc::Receiver<()>,
    release_leaf: Option<mpsc::Sender<()>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackTwoPage {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            serve_two_pages(&listener, &arrived_tx, release_rx, &shutdown_thread);
        });
        Self {
            port,
            leaf_arrived: arrived_rx,
            release_leaf: Some(release_tx),
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://loopback.test:{}{}", self.port, path)
    }

    fn release(&mut self) {
        if let Some(tx) = self.release_leaf.take() {
            let _ = tx.send(());
        }
    }
}

fn serve_two_pages(
    listener: &TcpListener,
    arrived_tx: &mpsc::Sender<()>,
    release_rx: mpsc::Receiver<()>,
    shutdown: &AtomicBool,
) {
    let mut served = 0_u8;
    let mut release_rx = Some(release_rx);
    while served < 2 && !shutdown.load(Ordering::Acquire) {
        let Ok((mut stream, _)) = listener.accept() else {
            break;
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut buf = [0_u8; 4096];
        let mut total = 0;
        while total < buf.len() {
            match stream.read(&mut buf[total..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let req = String::from_utf8_lossy(&buf[..total]);
        let path = req
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        if path == "/robots.txt" {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            continue;
        }
        let body = if path == "/leaf" {
            let _ = arrived_tx.send(());
            if let Some(rx) = release_rx.take() {
                let _ = rx.recv();
            }
            "<!doctype html><html><body>leaf</body></html>"
        } else {
            "<!doctype html><html><body>root</body></html>"
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
        served += 1;
    }
}

impl Drop for LoopbackTwoPage {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.release();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Synthetic `/proc` directory for driving real governor memory pressure
/// samples in-process without host sensitivity (ADR 0040).
struct SyntheticProc {
    root: std::path::PathBuf,
}

impl SyntheticProc {
    fn new(env: &TestEnv, name: &str, used_bytes: u64) -> Self {
        let root = env.folder().join(name);
        let files = [
            (
                "proc/meminfo",
                "MemTotal: 8388608 kB\nMemAvailable: 6291456 kB\n".to_owned(),
            ),
            (
                "proc/self/smaps_rollup",
                format!("Pss: {} kB\n", used_bytes / 1024),
            ),
            (
                "proc/self/stat",
                "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0\n".to_owned(),
            ),
            ("proc/self/cgroup", "0::/\n".to_owned()),
            ("proc/self/mountinfo", String::new()),
        ];
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Self { root }
    }

    fn set_used(&self, used_bytes: u64) {
        std::fs::write(
            self.root.join("proc/self/smaps_rollup"),
            format!("Pss: {} kB\n", used_bytes / 1024),
        )
        .unwrap();
    }

    fn system(&self) -> System {
        System::linux_files(self.root.join("proc"))
    }
}

/// Writes machine-level governor settings in the test home's user config,
/// fixing `governor.memory_allowance` to 256 MiB.
fn configure_governor(env: &TestEnv, sample_interval_ms: u64) {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    let allowance = 256 * MIB;
    std::fs::write(
        folder.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\n\
             governor.sample_interval = {sample_interval_ms}\n\
             governor.memory_allowance = {allowance}\n\
             governor.host_memory = false\n"
        ),
    )
    .unwrap();
}

/// Builds a Prometheus registry, meter provider, and engine [`Metrics`] handle.
fn metrics_rig() -> (prometheus::Registry, SdkMeterProvider, Metrics, CountedWork) {
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let metrics = Metrics::new(&provider.meter(METER));
    let work = metrics.counted_work().clone();
    (registry, provider, metrics, work)
}

/// Reads the Prometheus gauge/counter value named `metric` from `registry`.
fn metric_value(registry: &prometheus::Registry, metric: &str) -> Option<f64> {
    use prometheus::proto::MetricType;
    registry.gather().into_iter().find_map(|family| {
        if family.name() != metric {
            return None;
        }
        let sample = family.get_metric().first()?;
        match family.get_field_type() {
            MetricType::GAUGE => Some(sample.get_gauge().get_value()),
            MetricType::COUNTER => Some(sample.get_counter().get_value()),
            _ => None,
        }
    })
}

/// Builds `crawl.start` params targeting `LoopbackTwoPage` with `run_state`
/// settings and sequential handler concurrency.
fn loopback_start(run_id: &str, seed_urls: &[&str], run_state: Value) -> Value {
    let seeds: Vec<Value> = seed_urls
        .iter()
        .map(|url| json!({ "url": url, "label": "page" }))
        .collect();
    let mut start = json!({
        "run_id": run_id,
        "seeds": seeds,
        "labels": { "page": {} },
        "settings": {
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0 } },
            "network": { "resolve": { "loopback.test": ["127.0.0.1"] } },
            "egress": { "private_ranges": ["loopback.test"] },
            "site_preferences": { "respect_robots_txt": false },
            "crawl": { "handler": { "concurrency": 1 } },
        },
    });
    start["settings"]["run_state"] = run_state;
    start
}

/// System-clock [`goodfetch_engine::Dependencies`] for loopback TCP tests.
fn system_deps(env: &TestEnv, options: RunStateOptions) -> goodfetch_engine::Dependencies {
    let mut deps = default_dependencies(env, options);
    deps.clock = Clock::system();
    deps
}

fn open_ro(run_sqlite: &Path) -> Connection {
    Connection::open_with_flags(
        run_sqlite,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap()
}

fn independent_committed_records(run_sqlite: &Path) -> Vec<usize> {
    let connection = open_ro(run_sqlite);
    let mut statement = connection
        .prepare(
            "SELECT length(CAST(data AS BLOB)) FROM records WHERE dataset = 'pages' ORDER BY number",
        )
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| usize::try_from(row.unwrap()).unwrap())
        .collect()
}

fn independent_committed_kvs(run_sqlite: &Path) -> Vec<(String, String)> {
    let connection = open_ro(run_sqlite);
    let mut statement = connection
        .prepare("SELECT key, coalesce(value, '') FROM key_values ORDER BY key")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn independent_work_items(run_sqlite: &Path) -> Vec<(String, String)> {
    let connection = open_ro(run_sqlite);
    let mut statement = connection
        .prepare("SELECT url, status FROM work_items ORDER BY position")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

async fn wait_for_held_leaf(
    client: &mut super::Client,
    run_id: &str,
    server: &LoopbackTwoPage,
    handle: &mut impl FnMut(&Value) -> Reply,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if server.leaf_arrived.try_recv().is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for /leaf");
        let _ = client
            .call("run.progress", json!({ "run_id": run_id }), handle)
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_committed_records(
    run_sqlite: &Path,
    expected_count: usize,
    timeout: Duration,
) -> Vec<usize> {
    let deadline = Instant::now() + timeout;
    loop {
        let records = independent_committed_records(run_sqlite);
        if records.len() >= expected_count || Instant::now() >= deadline {
            return records;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_memory_drop(
    registry: &prometheus::Registry,
    before: f64,
    timeout: Duration,
) -> f64 {
    let deadline = Instant::now() + timeout;
    loop {
        let current = metric_value(registry, "goodfetch_run_state_memory_bytes").unwrap_or(0.0);
        if current < before || Instant::now() >= deadline {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Hold the leaf response on a real two-page loopback crawl. With pages and
/// interval thresholds off, a first 19,654-byte Record crosses 1,024 and 2,048
/// byte thresholds and is visible to an independent read-only connection while
/// `/leaf` is still held; a larger threshold keeps it private until close.
/// After close, both results are visible.
///
/// Covers: setting:run_state.batch.bytes, story:3-25
#[rstest]
#[case::threshold_1024(1_024, true)]
#[case::threshold_2048(2_048, true)]
#[case::threshold_larger(32_768, false)]
fn first_record_visibility_follows_byte_threshold_while_leaf_is_held(
    #[case] threshold_bytes: u64,
    #[case] expected_visible_while_held: bool,
) {
    let env = TestEnv::new();
    let mut server = LoopbackTwoPage::start();
    let root_url = server.url("/root");
    let leaf_url = server.url("/leaf");
    let run_id = format!("byte-threshold-{threshold_bytes}");
    let run_sqlite = run_folder(&env, &run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());

    let ((observed_while_held, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let root_for_handler = root_url.clone();
            let leaf_for_handler = leaf_url.clone();
            let mut handle = move |params: &Value| {
                if page_of(params) == root_for_handler {
                    Reply::Calls(
                        vec![(
                            "crawl_request.enqueue",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "url": leaf_for_handler,
                                "label": "page",
                            }),
                        )],
                        Box::new(Reply::Records(vec![record_of_exact_bytes(
                            "root",
                            FIRST_RECORD_BYTES,
                        )])),
                    )
                } else {
                    Reply::Records(vec![json!({ "page": "leaf" })])
                }
            };
            let start = loopback_start(
                &run_id,
                &[&root_url],
                json!({ "batch": { "pages": "none", "interval": "none", "bytes": threshold_bytes } }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, &run_id, &server, &mut handle).await;
            let visible = if expected_visible_while_held {
                wait_for_committed_records(&run_sqlite, 1, Duration::from_secs(2)).await
            } else {
                tokio::time::sleep(Duration::from_millis(80)).await;
                independent_committed_records(&run_sqlite)
            };
            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (visible, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    if expected_visible_while_held {
        assert_eq!(observed_while_held, vec![FIRST_RECORD_BYTES]);
    } else {
        assert_eq!(observed_while_held, Vec::<usize>::new());
    }
    let after_close = independent_committed_records(&run_sqlite);
    assert_eq!(after_close.len(), 2);
    assert_eq!(after_close[0], FIRST_RECORD_BYTES);
}

fn staged_visibility_calls(params: &Value) -> Vec<(&'static str, Value)> {
    let run_id = &params["run_id"];
    let attempt = json!({
        "crawl_request_id": params["crawl_request"]["id"],
        "lease_epoch": params["lease_epoch"],
    });
    vec![
        (
            "run.add_seed",
            json!({ "run_id": run_id, "seed": { "url": "https://shop.test/staged-seed", "label": "page" }, "attempt": attempt }),
        ),
        (
            "key_value_store.set",
            json!({ "run_id": run_id, "key": "staged_k", "value": "from_handler", "attempt": attempt }),
        ),
        (
            "key_value_store.get",
            json!({ "run_id": run_id, "key": "staged_k", "attempt": attempt }),
        ),
        (
            "key_value_store.get",
            json!({ "run_id": run_id, "key": "staged_k" }),
        ),
        ("key_value_store.keys", json!({ "run_id": run_id })),
        (
            "dataset.page",
            json!({ "run_id": run_id, "dataset": "pages" }),
        ),
        ("run.seeds", json!({ "run_id": run_id })),
        ("run.failed_requests", json!({ "run_id": run_id })),
        ("run.progress", json!({ "run_id": run_id })),
        (
            "key_value_store.set",
            json!({ "run_id": run_id, "key": "program_k", "value": "survives" }),
        ),
        (
            "key_value_store.get",
            json!({ "run_id": run_id, "key": "program_k" }),
        ),
    ]
}

/// Stage a seed and key under a handler Lease, read that key, inspect
/// committed lists, counts, errors and outcomes, make a separate program-level
/// write, and fail the attempt. Only the keyed read sees staged state; the
/// separate write waits for its own commit under the effective sync policy and
/// survives; observing progress neither forces a seal nor establishes a
/// recovery point (spec #4746, #4780; ADR 0142).
///
/// Covers: operation:key_value_store.get, operation:key_value_store.keys,
/// operation:run.add_seed, operation:run.progress, operation:run.outcomes,
/// operation:run.failed_requests, operation:dataset.page
#[test]
fn staged_seed_and_key_stay_private_until_commit_while_program_write_survives_failure() {
    let env = TestEnv::new();
    let vfs = CountingVfs::register();
    let run_id = "staged-visibility";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let options = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..RunStateOptions::default()
    };

    let ((replies, sync_before, sync_final, finished, outcomes, failed), _) = crawl_on(
        &super::engine(),
        || system_deps(&env, options.clone()),
        async |client| {
            let mut handle = |params: &Value| {
                Reply::Calls(
                    staged_visibility_calls(params),
                    Box::new(Reply::Fails("handler_failed", false)),
                )
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [{ "url": "https://shop.test/page/1", "label": "page" }],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "handler": { "concurrency": 1 }, "retry": { "max": 0, "handler_failed": false } },
                            "run_state": { "batch": { "pages": "none", "interval": "none", "bytes": 65_536, "sync": "each" } }
                        }
                    }),
                    &mut handle,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            let sync_before = vfs.syncs();
            let progress = client
                .call("run.progress", json!({ "run_id": run_id }), &mut handle)
                .await;
            assert!(progress["result"].is_object());
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            let sync_final = vfs.syncs();
            let outcomes = client
                .call("run.outcomes", json!({ "run_id": run_id }), &mut handle)
                .await;
            let failed = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": run_id }),
                    &mut handle,
                )
                .await;
            (
                client.replies.clone(),
                sync_before,
                sync_final,
                finished,
                outcomes,
                failed,
            )
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(replies[2]["result"]["value"], json!("from_handler"));
    assert_eq!(replies[3]["result"]["value"], Value::Null);
    assert_eq!(replies[4]["result"]["count"], json!(0));
    assert_eq!(replies[5]["result"]["through"], json!(0));
    assert!(
        replies[5]["result"]["records"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(
        replies[6]["result"]["seeds"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(
        replies[7]["result"]["failed_requests"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(replies[10]["result"]["value"], json!("survives"));
    assert!(sync_final > sync_before);
    assert_eq!(
        outcomes["result"]["outcomes"][0]["error"]["code"],
        json!("handler_failed")
    );
    assert_eq!(
        failed["result"]["requests"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        independent_committed_kvs(&run_sqlite),
        vec![("program_k".to_owned(), "\"survives\"".to_owned())]
    );
    assert_eq!(
        independent_work_items(&run_sqlite),
        vec![("https://shop.test/page/1".to_owned(), "failed".to_owned())]
    );
}

/// A zero-record attempt with no staged work contributes 0 bytes and does not
/// seal even at `run_state.batch.bytes = 1` (spec #4746, #4780).
///
/// Covers: setting:run_state.batch.bytes, story:3-25
#[test]
fn zero_record_attempt_contributes_zero_bytes_and_does_not_seal() {
    let env = TestEnv::new();
    let mut server = LoopbackTwoPage::start();
    let root_url = server.url("/root");
    let leaf_url = server.url("/leaf");
    let run_id = "zero-record-attempt";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());

    let ((items_while_held, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(Vec::new());
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({ "batch": { "pages": "none", "interval": "none", "bytes": 1 } }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let items = independent_work_items(&run_sqlite);
            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (items, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        items_while_held
            .iter()
            .find(|(url, _)| url.ends_with("/root"))
            .map(|(_, status)| status.as_str()),
        Some("pending"),
        "zero-record attempt must stay private while /leaf is held: {items_while_held:?}"
    );
}

/// Staged Key-value store work crosses `run_state.batch.bytes` once on commit
/// (spec #4746, #4780).
///
/// Covers: setting:run_state.batch.bytes, story:3-25
#[test]
fn staged_kv_work_crosses_byte_threshold_once_on_commit() {
    let env = TestEnv::new();
    let mut server = LoopbackTwoPage::start();
    let root_url = server.url("/root");
    let leaf_url = server.url("/leaf");
    let run_id = "staged-kv-bytes";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());

    let ((kvs_while_held, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let root_for_handler = root_url.clone();
            let mut handle = move |params: &Value| {
                if page_of(params) == root_for_handler {
                    let attempt = json!({
                        "crawl_request_id": params["crawl_request"]["id"],
                        "lease_epoch": params["lease_epoch"],
                    });
                    Reply::Calls(
                        vec![(
                            "key_value_store.set",
                            json!({
                                "run_id": params["run_id"],
                                "key": "staged_blob",
                                "value": "x".repeat(2_048),
                                "attempt": attempt,
                            }),
                        )],
                        Box::new(Reply::Records(Vec::new())),
                    )
                } else {
                    Reply::Records(Vec::new())
                }
            };
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({ "batch": { "pages": "none", "interval": "none", "bytes": 1_024 } }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            let deadline = Instant::now() + Duration::from_secs(2);
            let kvs = loop {
                let kvs = independent_committed_kvs(&run_sqlite);
                if !kvs.is_empty() || Instant::now() >= deadline {
                    break kvs;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (kvs, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(kvs_while_held.len(), 1);
    assert_eq!(kvs_while_held[0].0, "staged_blob");
}

/// Counting accepted row bytes never serializes any Record a second time
/// (`Row::RecordSerializations` == 1 per committed Record), and a lost-lease
/// late commit contributes zero rows and zero bytes (spec #4746, #4780).
///
/// Covers: setting:run_state.batch.bytes, story:3-25
#[test]
fn record_byte_counting_never_reserializes_and_lost_lease_contributes_zero() {
    let env = TestEnv::new();
    let (_registry, _provider, metrics, work) = metrics_rig();
    let engine = super::engine().with_metrics(metrics);
    let (finished, _) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                Reply::Records(vec![record_of_exact_bytes(
                    &page_of(params),
                    FIRST_RECORD_BYTES,
                )])
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "no-reserialize",
                        "seeds": [
                            { "url": "https://shop.test/p1", "label": "page" },
                            { "url": "https://shop.test/p2", "label": "page" },
                        ],
                        "labels": { "page": {} },
                        "settings": { "run_state": { "batch": { "pages": "none", "interval": "none", "bytes": 1_024 } } }
                    }),
                    &mut handle,
                )
                .await;
            assert!(started["result"].is_object());
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "no-reserialize" }),
                    &mut handle,
                )
                .await
        },
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(work.read(Row::RecordSerializations), 2);

    // Lost lease: late commit is refused and commits 0 bytes.
    let env2 = TestEnv::new();
    let run_id = "lost-lease-bytes";
    let run_sqlite = run_folder(&env2, run_id).join("run.sqlite");
    let (finished, transitions) = crawl_on(
        &super::engine(),
        || dependencies(&env2, RunStateOptions::default()),
        async |client| {
            client.late = Some(vec![record_of_exact_bytes("late", FIRST_RECORD_BYTES)]);
            let mut first = true;
            let mut handle = |_: &Value| {
                if first {
                    first = false;
                    Reply::Silent
                } else {
                    Reply::Records(vec![json!({ "page": "retry-ok" })])
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [{ "url": "https://shop.test/p1", "label": "page" }],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "retry": { "max": 1 } },
                            "run_state": { "batch": { "pages": "none", "interval": "none", "bytes": 1_024 } }
                        }
                    }),
                    &mut handle,
                )
                .await;
            assert!(started["result"].is_object());
            client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await
        },
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(
        transitions
            .iter()
            .any(|event| event["transition"] == "expire")
    );
    let committed = independent_committed_records(&run_sqlite);
    assert_eq!(committed.len(), 1);
    assert_ne!(committed[0], FIRST_RECORD_BYTES);
}

/// Page-only and coincident (page + bytes) triggers seal once with 1
/// transaction and 1 sync and zero reader-driven flushes (spec #4746, #4780).
///
/// Covers: setting:run_state.batch.pages, setting:run_state.batch.bytes
#[rstest]
#[case::page_only("page-only", json!({ "pages": 1, "interval": "none", "bytes": "none" }))]
#[case::coincident("coincident", json!({ "pages": 1, "interval": "none", "bytes": 1_024 }))]
fn page_only_and_coincident_triggers_seal_once_without_reader_flush(
    #[case] name: &str,
    #[case] batch_cfg: Value,
) {
    let env = TestEnv::new();
    let vfs = CountingVfs::register();
    let mut server = LoopbackTwoPage::start();
    let root_url = server.url("/root");
    let leaf_url = server.url("/leaf");
    let run_sqlite = run_folder(&env, name).join("run.sqlite");
    let (_registry, _provider, metrics, work) = metrics_rig();
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new()).with_metrics(metrics);

    let ((visible, txs_first, syncs_first, reader_extra_txs, finished), _) = crawl_on(
        &engine,
        || {
            system_deps(
                &env,
                RunStateOptions {
                    vfs: Some(vfs.name().to_owned()),
                    ..RunStateOptions::default()
                },
            )
        },
        async |client| {
            let root_for_handler = root_url.clone();
            let mut handle = move |params: &Value| {
                if page_of(params) == root_for_handler {
                    Reply::Records(vec![record_of_exact_bytes("root", FIRST_RECORD_BYTES)])
                } else {
                    Reply::Records(vec![json!({ "page": "leaf" })])
                }
            };
            let start =
                loopback_start(name, &[&root_url, &leaf_url], json!({ "batch": batch_cfg }));
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            let (tx_start, sync_start) = (work.read(Row::RunTransactions), vfs.syncs());
            wait_for_held_leaf(client, name, &server, &mut handle).await;
            let visible = wait_for_committed_records(&run_sqlite, 1, Duration::from_secs(2)).await;
            let txs_first = work.read(Row::RunTransactions) - tx_start;
            let syncs_first = vfs.syncs() - sync_start;

            let tx_before_read = work.read(Row::RunTransactions);
            let page = client
                .call(
                    "dataset.page",
                    json!({ "run_id": name, "dataset": "pages" }),
                    &mut handle,
                )
                .await;
            assert_eq!(page["result"]["through"], json!(1));
            let reader_extra_txs = work.read(Row::RunTransactions) - tx_before_read;

            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": name }), &mut handle)
                .await;
            (visible, txs_first, syncs_first, reader_extra_txs, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(visible, vec![FIRST_RECORD_BYTES]);
    assert_eq!(txs_first, 1);
    assert_eq!(syncs_first, 1);
    assert_eq!(reader_extra_txs, 0);
}

/// Timer-only trigger keeps the batch private before its interval and seals
/// once the interval elapses while `/leaf` is held (spec #4746, #4780).
///
/// Covers: setting:run_state.batch.interval
#[test]
fn timer_only_trigger_seals_once_interval_elapses_while_leaf_is_held() {
    let env = TestEnv::new();
    let mut server = LoopbackTwoPage::start();
    let root_url = server.url("/root");
    let leaf_url = server.url("/leaf");
    let run_id = "timer-only";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());

    let ((before_timer, after_timer, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "ok" })]);
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({ "batch": { "pages": "none", "interval": 250, "bytes": "none" } }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            let before_timer = independent_committed_records(&run_sqlite);
            let after_timer =
                wait_for_committed_records(&run_sqlite, 1, Duration::from_secs(2)).await;
            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (before_timer, after_timer, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(before_timer, Vec::<usize>::new());
    assert_eq!(after_timer.len(), 1);
}

/// All-disabled thresholds with a positive budget keep batches private while
/// held, and a one-off program write acts as a barrier that seals before
/// answering; `per_attempt: true` with zero budget and all thresholds `none`
/// preserves both claim and outcome barriers (spec #4746, #4780).
///
/// Covers: setting:run_state.batch.per_attempt, setting:run_state.memory.budget
#[test]
fn all_disabled_preserves_one_off_barrier_and_per_attempt_preserves_claim_and_outcome_barriers() {
    // 1. All-disabled with positive budget + one-off program write barrier.
    let env = TestEnv::new();
    let mut server = LoopbackTwoPage::start();
    let (root_url, leaf_url) = (server.url("/root"), server.url("/leaf"));
    let run_id = "all-disabled-one-off";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());
    let ((before_one_off, after_one_off, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "ok" })]);
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({
                    "memory": { "budget": 67_108_864 },
                    "batch": { "pages": "none", "interval": "none", "bytes": "none" },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let before = independent_committed_records(&run_sqlite);
            let set = client
                .call(
                    "key_value_store.set",
                    json!({ "run_id": run_id, "key": "marker", "value": true }),
                    &mut handle,
                )
                .await;
            assert!(set["result"].is_object());
            let after = independent_committed_records(&run_sqlite);
            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (before, after, finished)
        },
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(before_one_off, Vec::<usize>::new());
    assert_eq!(after_one_off.len(), 1);

    // 2. per_attempt: true with budget=0 + all thresholds none preserves claim & outcome barriers.
    let env2 = TestEnv::new();
    let mut server2 = LoopbackTwoPage::start();
    let (root2, leaf2) = (server2.url("/root"), server2.url("/leaf"));
    let run_id2 = "per-attempt-barriers";
    let run_sqlite2 = run_folder(&env2, run_id2).join("run.sqlite");
    let engine2 = engine_with(goodfetch_fetch_tier::FetchTiers::new());
    let ((items_held, records_held, finished2), _) = crawl_on(
        &engine2,
        || system_deps(&env2, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "ok" })]);
            let start = loopback_start(
                run_id2,
                &[&root2, &leaf2],
                json!({
                    "durability": "full",
                    "memory": { "budget": 0 },
                    "batch": { "pages": "none", "interval": "none", "bytes": "none" },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id2, &server2, &mut handle).await;
            let items = independent_work_items(&run_sqlite2);
            let records = independent_committed_records(&run_sqlite2);
            server2.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id2 }), &mut handle)
                .await;
            (items, records, finished)
        },
    );
    assert_eq!(finished2["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        items_held
            .iter()
            .find(|(u, _)| u.ends_with("/root"))
            .map(|(_, s)| s.as_str()),
        Some("succeeded")
    );
    assert_eq!(
        items_held
            .iter()
            .find(|(u, _)| u.ends_with("/leaf"))
            .map(|(_, s)| s.as_str()),
        Some("leased")
    );
    assert_eq!(records_held.len(), 1);
}

/// At positive budget with all triggers disabled, an atomic group crossing the
/// budget succeeds and seals pending state before eviction (spec #4746, #4780).
///
/// Covers: setting:run_state.memory.budget, story:3-25
#[test]
fn all_triggers_disabled_writes_pending_before_eviction_on_budget_exhaustion() {
    let env = TestEnv::new();
    let mut server = LoopbackTwoPage::start();
    let (root_url, leaf_url) = (server.url("/root"), server.url("/leaf"));
    let run_id = "exhaustion-all-none";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());

    let ((visible_after_overshoot, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let root_for_handler = root_url.clone();
            let mut handle = move |params: &Value| {
                if page_of(params) == root_for_handler {
                    Reply::Records(vec![record_of_exact_bytes("root", FIRST_RECORD_BYTES)])
                } else {
                    Reply::Records(vec![json!({ "page": "leaf" })])
                }
            };
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({
                    "memory": { "budget": 4_096 },
                    "batch": { "pages": "none", "interval": "none", "bytes": "none" },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            let visible = wait_for_committed_records(&run_sqlite, 1, Duration::from_secs(2)).await;
            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (visible, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(visible_after_overshoot, vec![FIRST_RECORD_BYTES]);
}

/// At positive budget with all triggers disabled, forced governor memory
/// pressure writes pending state FIRST and then evicts committed state
/// (spec #4746, #4780; ADR 0142).
///
/// Covers: setting:run_state.memory.budget, setting:governor.pressure, story:3-25
#[test]
fn all_triggers_disabled_writes_pending_before_eviction_on_memory_pressure() {
    let env = TestEnv::new();
    configure_governor(&env, 25);
    let proc = SyntheticProc::new(&env, "proc-all-none", 64 * MIB);
    let (registry, _provider, metrics, _) = metrics_rig();
    let mut server = LoopbackTwoPage::start();
    let (root_url, leaf_url) = (server.url("/root"), server.url("/leaf"));
    let run_id = "pressure-all-none";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new())
        .with_governor(proc.system())
        .with_metrics(metrics);

    let ((before_pressure, after_pressure, mem_before, mem_after, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "small" })]);
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({
                    "memory": { "budget": 67_108_864 },
                    "batch": { "pages": "none", "interval": "none", "bytes": "none" },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let before = independent_committed_records(&run_sqlite);
            let mem_before =
                metric_value(&registry, "goodfetch_run_state_memory_bytes").unwrap_or(0.0);

            proc.set_used(230 * MIB);
            let after = wait_for_committed_records(&run_sqlite, 1, Duration::from_secs(3)).await;
            let mem_after =
                wait_for_memory_drop(&registry, mem_before, Duration::from_secs(2)).await;

            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (before, after, mem_before, mem_after, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(before_pressure, Vec::<usize>::new());
    assert_eq!(after_pressure.len(), 1);
    assert!(mem_before > 0.0 && mem_after < mem_before);
}

/// With an active trigger (`pages = 1000`), forced governor memory pressure
/// evicts committed Frontier memory WITHOUT bringing the open batch's seal
/// forward (spec #4746, #4780; ADR 0142).
///
/// Covers: setting:run_state.memory.budget, setting:governor.pressure, story:3-25
#[test]
fn active_trigger_under_memory_pressure_evicts_committed_without_advancing_seal() {
    let env = TestEnv::new();
    configure_governor(&env, 25);
    let proc = SyntheticProc::new(&env, "proc-active-trigger", 64 * MIB);
    let (registry, _provider, metrics, _) = metrics_rig();
    let mut server = LoopbackTwoPage::start();
    let (root_url, leaf_url) = (server.url("/root"), server.url("/leaf"));
    let run_id = "pressure-active-trigger";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new())
        .with_governor(proc.system())
        .with_metrics(metrics);

    let ((mem_before, mem_after, records_under_pressure, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "unsealed" })]);
            let start = loopback_start(
                run_id,
                &[&root_url, &leaf_url],
                json!({
                    "memory": { "budget": 67_108_864 },
                    "batch": { "pages": 1_000, "interval": "none", "bytes": "none" },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, run_id, &server, &mut handle).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let mem_before =
                metric_value(&registry, "goodfetch_run_state_memory_bytes").unwrap_or(0.0);

            proc.set_used(230 * MIB);
            let mem_after =
                wait_for_memory_drop(&registry, mem_before, Duration::from_secs(3)).await;
            let records_under_pressure = independent_committed_records(&run_sqlite);

            server.release();
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (mem_before, mem_after, records_under_pressure, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(mem_before > 0.0 && mem_after < mem_before);
    assert_eq!(records_under_pressure, Vec::<usize>::new());
    assert_eq!(independent_committed_records(&run_sqlite).len(), 2);
}

/// Zero memory budget with an active trigger reads committed visits from the
/// run file and pending visits from memory without advancing the batch seal
/// (spec #4746, #4780; ADR 0142).
///
/// Covers: setting:run_state.memory.budget, story:3-25
#[test]
fn zero_budget_with_active_trigger_reads_both_committed_and_pending_state() {
    let env = TestEnv::new();
    let (registry, _provider, metrics, _) = metrics_rig();
    let run_id = "zero-budget-active";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = super::engine().with_metrics(metrics);

    let ((replies, finished), _) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let url = page_of(params);
                if url == "https://shop.test/p1" {
                    let enqueue = |target: &str| {
                        (
                            "crawl_request.enqueue",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "url": target,
                                "label": "page",
                            }),
                        )
                    };
                    Reply::Calls(
                        vec![
                            enqueue("https://shop.test/p3"),
                            enqueue("https://shop.test/p1"),
                            enqueue("https://shop.test/p3"),
                        ],
                        Box::new(Reply::Records(vec![json!({ "page": "p1" })])),
                    )
                } else {
                    Reply::Records(vec![json!({ "page": url })])
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [{ "url": "https://shop.test/p1", "label": "page" }],
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "handler": { "concurrency": 1 } },
                            "run_state": {
                                "memory": { "budget": 0 },
                                "batch": { "pages": 1_000, "interval": "none", "bytes": "none" },
                            }
                        }
                    }),
                    &mut handle,
                )
                .await;
            assert!(started["result"].is_object());
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (client.replies.clone(), finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(replies[0]["result"]["kind"], json!("added"));
    assert_eq!(replies[1]["result"]["kind"], json!("not_added"));
    assert_eq!(replies[1]["result"]["reason"], json!("duplicate"));
    assert_eq!(replies[2]["result"]["kind"], json!("not_added"));
    assert_eq!(replies[2]["result"]["reason"], json!("duplicate"));
    let spilled =
        metric_value(&registry, "goodfetch_run_state_spilled_lookups_total").unwrap_or(0.0);
    assert!(spilled >= 1.0, "spilled={spilled}");
    assert_eq!(independent_committed_records(&run_sqlite).len(), 2);
}
