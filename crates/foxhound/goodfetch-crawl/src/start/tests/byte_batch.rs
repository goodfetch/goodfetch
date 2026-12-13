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

use goodfetch_counted_work::{BatchSealCounts, CountedWork, Row};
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

/// Reusable multi-page loopback HTTP server that serves `/p1` immediately and
/// gates `/p2`, `/p3`, `/p4` one by one so tests can inspect committed SQLite
/// state and batch-seal counts between independent real byte seals.
struct LoopbackGated {
    port: u16,
    arrived: mpsc::Receiver<String>,
    release: mpsc::Sender<()>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackGated {
    fn start(total_pages: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            let mut served = 0_usize;
            while served < total_pages && !shutdown_thread.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if shutdown_thread.load(Ordering::Acquire) {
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
                    .unwrap_or("/")
                    .to_owned();
                if path == "/robots.txt" {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                if path != "/p1" {
                    let _ = arrived_tx.send(path.clone());
                    let _ = release_rx.recv();
                }
                let body = format!("<!doctype html><html><body>{path}</body></html>");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                served += 1;
            }
        });
        Self {
            port,
            arrived: arrived_rx,
            release: release_tx,
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://loopback.test:{}{}", self.port, path)
    }

    fn release_next(&self) {
        let _ = self.release.send(());
    }
}

impl Drop for LoopbackGated {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        for _ in 0..8 {
            let _ = self.release.send(());
        }
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

async fn wait_for_gated_path(
    client: &mut super::Client,
    run_id: &str,
    server: &LoopbackGated,
    expected_path: &str,
    handle: &mut impl FnMut(&Value) -> Reply,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(path) = server.arrived.try_recv() {
            assert_eq!(path, expected_path);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected_path}"
        );
        let _ = client
            .call("run.progress", json!({ "run_id": run_id }), handle)
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Induces three independent real byte seals on a live crawl, reconciling
/// `BatchSealCounts` against externally visible committed barriers and
/// `Row::RunBatches`, then proves a third genuinely early seal (a live
/// checkpoint sealing a below-threshold open batch) exceeds the bound of two
/// (spec #4746, #4781).
///
/// Covers: setting:run_state.batch.bytes, story:3-25
#[test]
fn three_independent_real_byte_seals_reconcile_counts_and_third_early_seal_exceeds_two() {
    // Part 1: Three independent real byte seals during one crawl.
    let env = TestEnv::new();
    let (_registry, _provider, metrics, work) = metrics_rig();
    let server = LoopbackGated::start(4);
    let urls = [
        server.url("/p1"),
        server.url("/p2"),
        server.url("/p3"),
        server.url("/p4"),
    ];
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let run_id = "three-byte-seals";
    let run_sqlite = run_folder(&env, run_id).join("run.sqlite");
    let engine = engine_with(goodfetch_fetch_tier::FetchTiers::new()).with_metrics(metrics);

    let ((mid_seals, finished), _) = crawl_on(
        &engine,
        || system_deps(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let url = page_of(params);
                if url.ends_with("/p4") {
                    Reply::Records(vec![json!({ "page": "p4-small" })])
                } else {
                    Reply::Records(vec![record_of_exact_bytes(&url, 18_000)])
                }
            };
            let start = loopback_start(
                run_id,
                &url_refs,
                json!({
                    "batch": { "pages": "none", "interval": "none", "bytes": 16_384 },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            let mut mid_seals = Vec::new();
            for (expected_records, gate_path) in [(1, "/p2"), (2, "/p3"), (3, "/p4")] {
                wait_for_gated_path(client, run_id, &server, gate_path, &mut handle).await;
                let visible = wait_for_committed_records(
                    &run_sqlite,
                    expected_records,
                    Duration::from_secs(3),
                )
                .await;
                assert_eq!(
                    visible.len(),
                    expected_records,
                    "byte seal #{expected_records} must be externally visible while {gate_path} is held"
                );
                mid_seals.push(work.batch_seals());
                server.release_next();
            }
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            (mid_seals, finished)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(independent_committed_records(&run_sqlite).len(), 4);
    assert_eq!(
        mid_seals
            .iter()
            .map(|seals| (seals.planned, seals.one_off, seals.early))
            .collect::<Vec<_>>(),
        vec![(1, 0, 1), (2, 0, 1), (3, 0, 1)],
        "each real byte seal must increment planned by 1 while early stays at startup (1)"
    );
    let final_seals = work.batch_seals();
    assert_eq!(
        final_seals,
        BatchSealCounts {
            planned: 3,
            one_off: 0,
            early: 2,
        },
        "final crawl must count 3 planned byte seals, 0 one-off, and exactly 2 early seals (start + stop)"
    );
    assert_eq!(final_seals.early, work.read(Row::RunBatches));
}

/// A third genuinely early seal (a live checkpoint sealing a below-threshold
/// open batch during a crawl) increases `early` (`Row::RunBatches`) to 3,
/// exceeding the bound of two (spec #4746, #4781).
///
/// Covers: setting:run_state.batch.bytes, story:3-25
#[test]
fn third_genuinely_early_seal_on_live_crawl_exceeds_bound_of_two() {
    let early_env = TestEnv::new();
    let (_reg2, _prov2, metrics2, work2) = metrics_rig();
    let mut server2 = LoopbackTwoPage::start();
    let (r_url, l_url) = (server2.url("/root"), server2.url("/leaf"));
    let early_run_id = "third-early-seal";
    let ckpt = early_env.folder().join("mid-early.sqlite");
    let ckpt_loc = ckpt.display().to_string();
    let engine2 = engine_with(goodfetch_fetch_tier::FetchTiers::new()).with_metrics(metrics2);

    let (finished2, _) = crawl_on(
        &engine2,
        || system_deps(&early_env, RunStateOptions::default()),
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "tiny" })]);
            let start = loopback_start(
                early_run_id,
                &[&r_url, &l_url],
                json!({
                    "batch": { "pages": "none", "interval": "none", "bytes": 65_536 },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            wait_for_held_leaf(client, early_run_id, &server2, &mut handle).await;
            let taken = client
                .call(
                    "run.checkpoint",
                    json!({ "run_id": early_run_id, "location": ckpt_loc }),
                    &mut handle,
                )
                .await;
            assert!(taken["result"].is_object(), "{taken}");
            server2.release();
            client
                .call("run.finish", json!({ "run_id": early_run_id }), &mut handle)
                .await
        },
    );

    assert_eq!(finished2["result"]["lifecycle"], json!("finished"));
    let seals2 = work2.batch_seals();
    assert_eq!(seals2.planned, 0);
    assert_eq!(seals2.one_off, 0);
    assert_eq!(
        seals2.early, 3,
        "a third genuinely early seal must exceed 2"
    );
    assert_eq!(seals2.early, work2.read(Row::RunBatches));
}

/// On a live keep-alive crawl, explicit one-off calls (`key_value_store.set`
/// and `run.add_seed`) count under `one_off` without charging `F2.batches`, and
/// repeated empty drains (`run.checkpoint` with no open batch) commit nothing
/// (spec #4746, #4781).
///
/// Covers: setting:crawl.keep_alive, story:3-25
#[test]
fn keep_alive_shared_one_off_commit_and_repeated_empty_drain() {
    let env = TestEnv::new();
    let (_registry, _provider, metrics, work) = metrics_rig();
    let engine = super::engine().with_metrics(metrics);
    let ckpt1 = env.folder().join("idle-1.sqlite").display().to_string();
    let ckpt2 = env.folder().join("idle-2.sqlite").display().to_string();
    let run_id = "keep-alive-one-off";

    let ((after_drain, after_one_offs, after_empty_drains, txs_during_empty_drains, finished), _) =
        crawl_on(
            &engine,
            || dependencies(&env, RunStateOptions::default()),
            async |client| {
                let mut handle = |_: &Value| Reply::Records(vec![json!({ "page": "p1" })]);
                let start = json!({
                    "run_id": run_id,
                    "seeds": [{ "url": "https://shop.test/p1", "label": "page" }],
                    "labels": { "page": {} },
                    "settings": {
                        "crawl": { "keep_alive": true, "handler": { "concurrency": 1 } },
                        "run_state": { "batch": { "pages": 1_000, "interval": "none", "bytes": "none" } },
                    },
                });
                assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
                let outcomes = client
                    .call("run.outcomes", json!({ "run_id": run_id }), &mut handle)
                    .await;
                assert_eq!(
                    outcomes["result"]["outcomes"][0]["kind"],
                    json!("succeeded")
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                let after_drain = work.batch_seals();

                let (kv, seed) = client
                    .call_pair(
                        ("key_value_store.set", json!({ "run_id": run_id, "key": "tag", "value": "v1" })),
                        ("run.add_seed", json!({ "run_id": run_id, "seed": { "url": "https://shop.test/p1", "label": "page" } })),
                        &mut handle,
                    )
                    .await;
                assert!(kv["result"].is_object() && seed["result"].is_object());
                let after_one_offs = work.batch_seals();

                let tx_before_empty = work.read(Row::RunTransactions);
                for location in [ckpt1, ckpt2] {
                    assert!(
                        client
                            .call(
                                "run.checkpoint",
                                json!({ "run_id": run_id, "location": location }),
                                &mut handle
                            )
                            .await["result"]
                            .is_object()
                    );
                }
                let txs_during_empty_drains = work.read(Row::RunTransactions) - tx_before_empty;
                let after_empty_drains = work.batch_seals();
                let finished = client
                    .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                    .await;
                (
                    after_drain,
                    after_one_offs,
                    after_empty_drains,
                    txs_during_empty_drains,
                    finished,
                )
            },
        );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(
        after_one_offs.one_off > after_drain.one_off,
        "one-off calls must count under one_off: before={after_drain:?} after={after_one_offs:?}"
    );
    assert_eq!(after_one_offs.early, after_drain.early);
    assert_eq!(txs_during_empty_drains, 0);
    assert_eq!(after_empty_drains, after_one_offs);
}

/// Default `batch` reports effective sync `each` in `config.explain` and
/// fsyncs on its planned byte seal (spec #4746, #4781).
///
/// Covers: setting:run_state.durability, setting:run_state.batch.sync
#[test]
fn default_batch_reports_and_enforces_effective_sync_each() {
    let each_env = TestEnv::new();
    let each_vfs = CountingVfs::register();
    let mut each_server = LoopbackTwoPage::start();
    let (e_root, e_leaf) = (each_server.url("/root"), each_server.url("/leaf"));
    let each_sqlite = run_folder(&each_env, "sync-each").join("run.sqlite");
    let each_engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());
    let ((each_explain, each_syncs_added), _) = crawl_on(
        &each_engine,
        || {
            system_deps(
                &each_env,
                RunStateOptions {
                    vfs: Some(each_vfs.name().to_owned()),
                    ..RunStateOptions::default()
                },
            )
        },
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![record_of_exact_bytes("r", 18_000)]);
            let explained = client
                .call(
                    "config.explain",
                    json!({ "keys": ["run_state.durability", "run_state.batch.sync"] }),
                    &mut handle,
                )
                .await;
            let start = loopback_start(
                "sync-each",
                &[&e_root, &e_leaf],
                json!({
                    "durability": "batch",
                    "batch": { "pages": "none", "interval": "none", "bytes": 16_384 },
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            let syncs_before_byte_seal = each_vfs.syncs();
            wait_for_held_leaf(client, "sync-each", &each_server, &mut handle).await;
            let visible = wait_for_committed_records(&each_sqlite, 1, Duration::from_secs(3)).await;
            assert_eq!(visible.len(), 1);
            let syncs_added = each_vfs.syncs() - syncs_before_byte_seal;
            each_server.release();
            let _ = client
                .call("run.finish", json!({ "run_id": "sync-each" }), &mut handle)
                .await;
            (explained, syncs_added)
        },
    );
    let each_sync_setting = each_explain["result"]["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == "run_state.batch.sync")
        .unwrap();
    assert_eq!(each_sync_setting["value"], json!("each"));
    assert!(
        each_syncs_added >= 1,
        "default batch (effective sync each) must fsync on its planned byte seal"
    );
}

/// Configured `run_state.batch.sync: interval` with `commit_interval` reports
/// effective sync `interval`, commits the planned byte seal unsynced, and
/// syncs once `commit_interval` elapses (spec #4746, #4781).
///
/// Covers: setting:run_state.batch.sync, setting:run_state.commit_interval
#[test]
fn configured_interval_sync_defers_byte_seal_fsync_until_commit_interval() {
    let int_env = TestEnv::new();
    let int_folder = int_env.home().join("1");
    std::fs::create_dir_all(&int_folder).unwrap();
    std::fs::write(
        int_folder.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings]\nrun_state.durability = \"batch\"\nrun_state.batch.sync = \"interval\"\nrun_state.commit_interval = 250\n",
    )
    .unwrap();
    let int_vfs = CountingVfs::register();
    let mut int_server = LoopbackTwoPage::start();
    let (i_root, i_leaf) = (int_server.url("/root"), int_server.url("/leaf"));
    let int_sqlite = run_folder(&int_env, "sync-interval").join("run.sqlite");
    let int_engine = engine_with(goodfetch_fetch_tier::FetchTiers::new());
    let ((int_explain, syncs_at_seal, syncs_after_interval), _) = crawl_on(
        &int_engine,
        || {
            system_deps(
                &int_env,
                RunStateOptions {
                    vfs: Some(int_vfs.name().to_owned()),
                    ..RunStateOptions::default()
                },
            )
        },
        async |client| {
            let mut handle = |_: &Value| Reply::Records(vec![record_of_exact_bytes("r", 18_000)]);
            let explained = client
                .call(
                    "config.explain",
                    json!({ "keys": ["run_state.batch.sync", "run_state.commit_interval"] }),
                    &mut handle,
                )
                .await;
            let start = loopback_start(
                "sync-interval",
                &[&i_root, &i_leaf],
                json!({
                    "durability": "batch",
                    "batch": {
                        "sync": "interval",
                        "pages": "none",
                        "interval": "none",
                        "bytes": 16_384,
                    },
                    "commit_interval": 250,
                }),
            );
            assert!(client.call("crawl.start", start, &mut handle).await["result"].is_object());
            let syncs_after_start = int_vfs.syncs();
            wait_for_held_leaf(client, "sync-interval", &int_server, &mut handle).await;
            let visible = wait_for_committed_records(&int_sqlite, 1, Duration::from_secs(3)).await;
            assert_eq!(visible.len(), 1);
            let syncs_at_seal = int_vfs.syncs() - syncs_after_start;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let syncs_after_interval = int_vfs.syncs() - syncs_after_start;
            int_server.release();
            let _ = client
                .call(
                    "run.finish",
                    json!({ "run_id": "sync-interval" }),
                    &mut handle,
                )
                .await;
            (explained, syncs_at_seal, syncs_after_interval)
        },
    );
    let int_settings = int_explain["result"]["settings"].as_array().unwrap();
    assert_eq!(
        int_settings
            .iter()
            .find(|e| e["key"] == "run_state.batch.sync")
            .unwrap()["value"],
        json!("interval")
    );
    assert_eq!(
        int_settings
            .iter()
            .find(|e| e["key"] == "run_state.commit_interval")
            .unwrap()["value"],
        json!(250)
    );
    assert_eq!(
        syncs_at_seal, 0,
        "planned byte seal under sync: interval must commit unsynced before commit_interval"
    );
    assert!(
        syncs_after_interval >= 1,
        "owed batch under sync: interval must sync once commit_interval elapses"
    );
}

/// With item A delivered and item B pending at `run_state.durability: off`:
/// 1. A clean stop (`run.pause`) resumes only B with zero repeated delivery.
/// 2. After an abrupt exit (`unclean` mark set), offline `run.checkpoint` is
///    refused, `run.resume` discards the unclean Run file, and a fresh start
///    runs A again while keeping prior external acknowledgements separate so
///    the repeated delivery of A is identified.
/// 3. Restoring an independent live Checkpoint saved at A resumes under a
///    stronger durability policy (`batch`) with only B remaining and zero
///    repeated delivery of A (spec #4746, #4781).
///
/// Covers: story:3-27, story:3-30, story:3-34, operation:run.pause,
/// operation:run.checkpoint, operation:run.resume
#[test]
fn off_durability_clean_stop_abrupt_crash_and_live_checkpoint_recovery_with_delivery_reconciliation()
 {
    let seed_a = "https://shop.test/a";
    let seed_b = "https://shop.test/b";
    let two_seeds = json!([
        { "url": seed_a, "label": "page" },
        { "url": seed_b, "label": "page" },
    ]);

    // 1. Clean stop at `off`: A delivered, B pending -> resume runs ONLY B.
    let clean_env = TestEnv::in_memory();
    let clean_deliveries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let clean_log_1 = Arc::clone(&clean_deliveries);
    let clean_engine_1 = super::engine();
    crawl_on(
        &clean_engine_1,
        || dependencies(&clean_env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let url = page_of(params);
                if url == seed_a {
                    clean_log_1.lock().unwrap().push("A".to_owned());
                    Reply::Records(vec![json!({ "id": "A" })])
                } else {
                    Reply::Silent
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "off-clean",
                        "seeds": two_seeds,
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "handler": { "concurrency": 1 } },
                            "run_state": { "durability": "off" },
                        },
                    }),
                    &mut handle,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            loop {
                let _ = client
                    .call(
                        "run.progress",
                        json!({ "run_id": "off-clean" }),
                        &mut handle,
                    )
                    .await;
                if !clean_log_1.lock().unwrap().is_empty() {
                    // Let A's attempt outcome reach the open batch before pausing.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let paused = client
                .call("run.pause", json!({ "run_id": "off-clean" }), &mut handle)
                .await;
            assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        },
    );
    assert_eq!(*clean_deliveries.lock().unwrap(), vec!["A".to_owned()]);

    let clean_log_2 = Arc::clone(&clean_deliveries);
    let clean_engine_2 = super::engine();
    let (clean_finished, _) = crawl_on(
        &clean_engine_2,
        || dependencies(&clean_env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let id = if page_of(params) == seed_a { "A" } else { "B" };
                clean_log_2.lock().unwrap().push(id.to_owned());
                Reply::Records(vec![json!({ "id": id })])
            };
            let resumed = client
                .call("run.resume", json!({ "run_id": "off-clean" }), &mut handle)
                .await;
            assert_eq!(
                resumed["result"]["lifecycle"],
                json!("running"),
                "{resumed}"
            );
            client
                .call("run.finish", json!({ "run_id": "off-clean" }), &mut handle)
                .await
        },
    );
    assert_eq!(clean_finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        *clean_deliveries.lock().unwrap(),
        vec!["A".to_owned(), "B".to_owned()],
        "clean stop at off must resume only B with zero repeated delivery of A"
    );
}

/// Runs a two-item crawl (`A` delivered, `B` pending) at `off`, saves an
/// independent live Checkpoint at `A`, then plants the `unclean` mark to model
/// an abrupt crash.
fn seed_abrupt_off_crawl_with_checkpoint(
    crash_env: &TestEnv,
    crash_ckpt: &Path,
    external_acks: &Arc<std::sync::Mutex<Vec<String>>>,
) {
    let seed_a = "https://shop.test/a";
    let seed_b = "https://shop.test/b";
    let two_seeds = json!([
        { "url": seed_a, "label": "page" },
        { "url": seed_b, "label": "page" },
    ]);
    let ckpt_loc = crash_ckpt.display().to_string();
    let acks_1 = Arc::clone(external_acks);
    crawl_on(
        &super::engine(),
        || dependencies(crash_env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let url = page_of(params);
                if url == seed_a {
                    acks_1.lock().unwrap().push("A".to_owned());
                    Reply::Records(vec![json!({ "id": "A" })])
                } else {
                    Reply::Silent
                }
            };
            assert!(
                client
                    .call(
                        "crawl.start",
                        json!({
                            "run_id": "off-abrupt",
                            "seeds": two_seeds,
                            "labels": { "page": {} },
                            "settings": {
                                "crawl": { "handler": { "concurrency": 1 } },
                                "run_state": { "durability": "off" },
                            },
                        }),
                        &mut handle,
                    )
                    .await["result"]
                    .is_object()
            );
            loop {
                let taken = client
                    .call(
                        "run.checkpoint",
                        json!({ "run_id": "off-abrupt", "location": ckpt_loc }),
                        &mut handle,
                    )
                    .await;
                assert!(taken["result"].is_object(), "{taken}");
                let items = independent_work_items(crash_ckpt);
                if items.iter().any(|(u, s)| u == seed_a && s == "succeeded")
                    && items.iter().any(|(u, s)| u == seed_b && s != "succeeded")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = client
                .call("run.pause", json!({ "run_id": "off-abrupt" }), &mut handle)
                .await;
        },
    );
    let crash_sqlite = run_folder(crash_env, "off-abrupt").join("run.sqlite");
    Connection::open(&crash_sqlite)
        .unwrap()
        .execute("INSERT OR IGNORE INTO unclean (id) VALUES (1)", [])
        .unwrap();
}

/// After an abrupt exit at `off`, offline `run.checkpoint` is refused,
/// `run.resume` discards the unclean Run file, starting over repeats A while
/// preserving prior external acknowledgements, and separately restoring the
/// independent live Checkpoint at A under `batch` runs ONLY B (spec #4746,
/// #4781).
///
/// Covers: story:3-27, story:3-30, story:3-34, operation:run.checkpoint,
/// operation:run.resume
#[test]
fn off_durability_abrupt_exit_discards_unclean_file_and_restores_saved_live_checkpoint() {
    let seed_a = "https://shop.test/a";
    let seed_b = "https://shop.test/b";
    let two_seeds = json!([
        { "url": seed_a, "label": "page" },
        { "url": seed_b, "label": "page" },
    ]);
    let crash_env = TestEnv::in_memory();
    let external_acks = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let crash_ckpt = crash_env
        .folder()
        .join("independent")
        .join("checkpoint-at-a.sqlite");
    let refused_offline = crash_env
        .folder()
        .join("independent")
        .join("refused-offline.sqlite");
    seed_abrupt_off_crawl_with_checkpoint(&crash_env, &crash_ckpt, &external_acks);

    let acks_restart = Arc::clone(&external_acks);
    let refused_loc = refused_offline.display().to_string();
    let ((offline_refused, local_resumed, restarted, restart_finished), _) = crawl_on(
        &super::engine(),
        || dependencies(&crash_env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let id = if page_of(params) == seed_a { "A" } else { "B" };
                acks_restart.lock().unwrap().push(id.to_owned());
                Reply::Records(vec![json!({ "id": id })])
            };
            let offline_refused = client
                .call(
                    "run.checkpoint",
                    json!({ "run_id": "off-abrupt", "location": refused_loc }),
                    &mut handle,
                )
                .await;
            let local_resumed = client
                .call("run.resume", json!({ "run_id": "off-abrupt" }), &mut handle)
                .await;
            let restarted = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "off-abrupt",
                        "seeds": two_seeds,
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "handler": { "concurrency": 1 } },
                            "run_state": { "durability": "off" },
                        },
                    }),
                    &mut handle,
                )
                .await;
            let restart_finished = client
                .call("run.finish", json!({ "run_id": "off-abrupt" }), &mut handle)
                .await;
            (offline_refused, local_resumed, restarted, restart_finished)
        },
    );
    assert_eq!(
        offline_refused["error"]["data"]["code"],
        json!("run_state_unavailable")
    );
    assert!(!refused_offline.exists());
    assert_eq!(
        local_resumed["error"]["data"]["code"],
        json!("run_not_found")
    );
    assert_eq!(restarted["result"]["started_as"], json!("new"));
    assert_eq!(restart_finished["result"]["lifecycle"], json!("finished"));
    let all_acks = external_acks.lock().unwrap().clone();
    assert_eq!(
        all_acks,
        vec!["A".to_owned(), "A".to_owned(), "B".to_owned()]
    );
    assert_eq!(all_acks.iter().filter(|id| id.as_str() == "A").count(), 2);

    restore_live_checkpoint_under_batch_and_verify_only_b_runs(&crash_ckpt, seed_a);
}

fn restore_live_checkpoint_under_batch_and_verify_only_b_runs(crash_ckpt: &Path, seed_a: &str) {
    let restore_env = TestEnv::in_memory();
    let restore_cfg_dir = restore_env.home().join("1");
    std::fs::create_dir_all(&restore_cfg_dir).unwrap();
    std::fs::write(
        restore_cfg_dir.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings]\npoliteness.domain.delay = 0\npoliteness.domain.concurrency = 64\nrun_state.durability = \"batch\"\n",
    )
    .unwrap();
    let recovered_local_deliveries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recovered_log = Arc::clone(&recovered_local_deliveries);
    let restore_ckpt = crash_ckpt.display().to_string();
    let ((restored, restore_finished), _) = crawl_on(
        &super::engine(),
        || default_dependencies(&restore_env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                let id = if page_of(params) == seed_a { "A" } else { "B" };
                recovered_log.lock().unwrap().push(id.to_owned());
                Reply::Records(vec![json!({ "id": id })])
            };
            let restored = client
                .call(
                    "run.resume",
                    json!({ "run_id": "off-abrupt", "checkpoint": restore_ckpt }),
                    &mut handle,
                )
                .await;
            let restore_finished = client
                .call("run.finish", json!({ "run_id": "off-abrupt" }), &mut handle)
                .await;
            (restored, restore_finished)
        },
    );
    assert_eq!(
        restored["result"]["lifecycle"],
        json!("running"),
        "{restored}"
    );
    assert_eq!(restore_finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        *recovered_local_deliveries.lock().unwrap(),
        vec!["B".to_owned()]
    );
    assert!(
        restore_finished["result"]["weakened"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|e| e["key"] == "run_state.durability")),
        "stronger-policy resume must retain earlier `off` weakening history: {restore_finished}"
    );
}

#[derive(Clone, Copy)]
enum ReaderObservers {
    Count(usize),
    PausedConsumer,
}

fn record_notifications_for(arrivals: &[(Value, tokio::time::Instant)], id: &str) -> usize {
    arrivals
        .iter()
        .filter(|(msg, _)| {
            msg.get("method").and_then(Value::as_str) == Some("$/record")
                && msg["params"]["id"] == json!(id)
        })
        .count()
}

fn spawn_ro_reader_thread(
    path: std::path::PathBuf,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        let conn = open_ro(&path);
        let mut prev = 0_usize;
        let mut reads = 0_usize;
        while !stop.load(Ordering::Acquire) {
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM records WHERE dataset = 'pages'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let count = usize::try_from(count).unwrap();
            assert!(
                count >= prev,
                "committed record count regressed {prev}->{count}"
            );
            prev = count;
            reads += 1;
            std::thread::sleep(Duration::from_millis(2));
        }
        reads
    })
}

async fn attach_observers(
    client: &mut super::Client,
    run_id: &str,
    run_sqlite: &Path,
    observers: ReaderObservers,
    stop: &Arc<AtomicBool>,
) -> (
    Vec<std::thread::JoinHandle<usize>>,
    Option<(Connection, usize)>,
) {
    let mut handles = Vec::new();
    match observers {
        ReaderObservers::Count(reader_count) => {
            for idx in 0..reader_count {
                let stream_id = format!("reader-{idx}");
                client
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": stream_id,
                        "method": "run.records",
                        "params": { "run_id": run_id, "dataset": "pages" },
                    }))
                    .await;
                client
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/credit",
                        "params": { "id": stream_id, "credits": 100 },
                    }))
                    .await;
                handles.push(spawn_ro_reader_thread(
                    run_sqlite.to_owned(),
                    Arc::clone(stop),
                ));
            }
            (handles, None)
        }
        ReaderObservers::PausedConsumer => {
            client
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": "paused-reader",
                    "method": "run.records",
                    "params": { "run_id": run_id, "dataset": "pages" },
                }))
                .await;
            let conn = open_ro(run_sqlite);
            conn.execute_batch("BEGIN DEFERRED").unwrap();
            let initial: i64 = conn
                .query_row(
                    "SELECT count(*) FROM records WHERE dataset = 'pages'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            (handles, Some((conn, usize::try_from(initial).unwrap())))
        }
    }
}

async fn drain_reader_streams(
    client: &mut super::Client,
    run_id: &str,
    observers: ReaderObservers,
    handle: &mut impl FnMut(&Value) -> Reply,
) -> (usize, Vec<usize>) {
    let paused_while_paused = record_notifications_for(&client.arrivals, "paused-reader");
    if matches!(observers, ReaderObservers::PausedConsumer) {
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "method": "$/credit",
                "params": { "id": "paused-reader", "credits": 100 },
            }))
            .await;
    }
    let expected_ids: Vec<String> = match observers {
        ReaderObservers::Count(n) => (0..n).map(|i| format!("reader-{i}")).collect(),
        ReaderObservers::PausedConsumer => vec!["paused-reader".to_owned()],
    };
    if !expected_ids.is_empty() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !expected_ids
            .iter()
            .all(|id| record_notifications_for(&client.arrivals, id) == 6)
        {
            assert!(Instant::now() < deadline, "timed out draining run.records");
            let _ = client
                .call("run.outcomes", json!({ "run_id": run_id }), handle)
                .await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    (
        paused_while_paused,
        expected_ids
            .iter()
            .map(|id| record_notifications_for(&client.arrivals, id))
            .collect(),
    )
}

fn run_crawl_with_observers(observers: ReaderObservers) -> (u64, u64, BatchSealCounts, usize) {
    let env = TestEnv::new();
    let (_registry, _provider, metrics, work) = metrics_rig();
    let run_id = match observers {
        ReaderObservers::Count(n) => format!("readers-{n}"),
        ReaderObservers::PausedConsumer => "readers-paused".to_owned(),
    };
    let run_sqlite = run_folder(&env, &run_id).join("run.sqlite");
    let engine = super::engine().with_metrics(metrics);
    let seeds: Vec<Value> = (1..=6)
        .map(|i| json!({ "url": format!("https://shop.test/p{i}"), "label": "page" }))
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let ((finished, observer_handles, paused_snapshot, stream_counts), _) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let mut handle = |params: &Value| {
                Reply::Records(vec![record_of_exact_bytes(&page_of(params), 10_000)])
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds,
                        "labels": { "page": {} },
                        "settings": {
                            "crawl": { "handler": { "concurrency": 1 } },
                            "run_state": {
                                "batch": { "pages": "none", "interval": "none", "bytes": 16_384 },
                            },
                        },
                    }),
                    &mut handle,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            let (handles, paused_conn) =
                attach_observers(client, &run_id, &run_sqlite, observers, &stop).await;
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handle)
                .await;
            stop.store(true, Ordering::Release);
            let stream_counts = drain_reader_streams(client, &run_id, observers, &mut handle).await;
            let paused_snapshot = paused_conn.map(|(conn, initial)| {
                let while_paused: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM records WHERE dataset = 'pages'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                conn.execute_batch("COMMIT").unwrap();
                let after_resume: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM records WHERE dataset = 'pages'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                (
                    initial,
                    usize::try_from(while_paused).unwrap(),
                    usize::try_from(after_resume).unwrap(),
                )
            });
            (finished, handles, paused_snapshot, stream_counts)
        },
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    for handle in observer_handles {
        assert!(handle.join().unwrap() >= 1);
    }
    if matches!(observers, ReaderObservers::PausedConsumer) {
        assert_eq!(stream_counts.0, 0);
    }
    assert!(stream_counts.1.iter().all(|count| *count == 6));
    if let Some((initial, while_paused, after_resume)) = paused_snapshot {
        assert_eq!((while_paused, after_resume), (initial, 6));
    }
    (
        work.read(Row::RunTransactions),
        work.read(Row::WriterReads),
        work.batch_seals(),
        independent_committed_records(&run_sqlite).len(),
    )
}

/// With 0, 1, and 8 concurrent live `run.records` + `$/credit` readers (beside
/// independent SQLite read-only connections) and with a paused consumer (both
/// a 0-credit `run.records` stream per ADR 0103 and an open SQLite WAL read
/// snapshot), the crawl still progresses to completion and observers force
/// zero extra writer commits, zero writer reads, and zero early seals compared
/// to the 0-reader baseline (spec #4746, #4781; coordinates with #4707).
///
/// Covers: story:3-25, operation:run.records
#[test]
fn concurrent_readers_and_paused_consumer_never_block_crawl_or_force_extra_commits() {
    let (base_txs, base_writer_reads, base_seals, base_records) =
        run_crawl_with_observers(ReaderObservers::Count(0));
    assert_eq!(base_records, 6);
    assert_eq!(base_writer_reads, 0);
    assert_eq!(
        base_seals,
        BatchSealCounts {
            planned: 3,
            one_off: 0,
            early: 2,
        }
    );

    for (label, mode) in [
        ("1 active reader", ReaderObservers::Count(1)),
        ("8 concurrent readers", ReaderObservers::Count(8)),
        ("paused consumer", ReaderObservers::PausedConsumer),
    ] {
        let (txs, writer_reads, seals, records) = run_crawl_with_observers(mode);
        assert_eq!(records, 6, "{label}: all 6 records must commit");
        assert_eq!(writer_reads, 0, "{label}: zero writer reads");
        assert_eq!(txs, base_txs, "{label}: zero extra writer transactions");
        assert_eq!(seals, base_seals, "{label}: zero extra batch seals");
    }
}
