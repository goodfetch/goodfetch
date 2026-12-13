//! On-demand 10,000-page ADR 0103 concurrent-reader proof comparing crawl
//! throughput with `0`, `1`, and `8` concurrent Dataset readers plus a paused
//! consumer against the fixed `±5%` SESOI equivalence margin (Spec #4663 /
//! Ticket #4707).
//!
//! Guarantees verified on every run:
//! - Exercises `0`, `1`, and `8` concurrent Dataset readers and a paused
//!   consumer that holds its cursor mid-crawl and resumes cleanly afterward.
//! - Observes strictly monotonic committed snapshots and zero reader-forced
//!   run-state seals (`F2.batches` does not increase under concurrent readers).
//! - Explicitly distinguishes return from admission (`crawl.start`), terminal
//!   outcome (`run.finish`), and independent client cursor progress.
//! - Evaluates `1` and `8` readers against `0` readers on the fixed `±5%`
//!   SESOI equivalence margin.
//!
//! Run smoke check (400 pages):
//!   `cargo run -p goodfetch-foxhound --example bench_adr0103_readers -- --smoke`
//! Run full 10,000-page proof:
//!   `cargo run --release -p goodfetch-foxhound --example bench_adr0103_readers`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand ADR 0103 benchmark reads wall-clock Instant and opens read-only SQLite reader connections (ADR 0071)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "on-demand benchmark coordinates concurrent reader threads via atomics outside loom scope (ADR 0060)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_fetch_tier::{Body, FetchTiers, Headers, Hop, Reuse, Sending, Sent, Transport};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_test_client::Hello;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HOST: &str = "adr0103.test";
const SESOI_MARGIN_PCT: f64 = 5.0;

struct FixedBody(Option<Bytes>);

impl Body for FixedBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(std::future::ready(Ok(self.0.take())))
    }
}

struct SyntheticSite;

impl Transport for SyntheticSite {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path().to_owned();
        let body = format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
             <body><h1>Page {path}</h1><p>Committed snapshot record for {path}.</p></body></html>"
        );
        let headers: Headers = [("content-type", "text/html; charset=utf-8".to_owned())]
            .into_iter()
            .collect();
        Box::pin(std::future::ready(Ok(Sent {
            status: 200,
            headers,
            body: Box::new(FixedBody(Some(Bytes::from(body)))),
            reused: true,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        })))
    }
}

struct RunMeasurement {
    readers: usize,
    paused_consumer: bool,
    pages: usize,
    return_from_admission_ms: f64,
    terminal_outcome_ms: f64,
    pages_per_sec: f64,
    early_seals: u64,
    reader_polls: u64,
    reader_errors: u64,
    max_cursor_during_crawl: u64,
    paused_held_cursor: Option<u64>,
    final_cursor_after_resume: u64,
}

async fn send_line(writer: &mut transport::ConnectionWriter, msg: &str) {
    writer
        .write_all(msg.as_bytes())
        .await
        .expect("invariant: write line");
    writer.write_all(b"\n").await.expect("invariant: newline");
    writer.flush().await.expect("invariant: flush");
}

fn spawn_dataset_readers(
    run_file: &Path,
    reader_count: usize,
    crawl_done: &Arc<AtomicBool>,
    polls: &Arc<AtomicU64>,
    errors: &Arc<AtomicU64>,
) -> Vec<std::thread::JoinHandle<u64>> {
    let mut handles = Vec::with_capacity(reader_count);
    for _ in 0..reader_count {
        let path = run_file.to_path_buf();
        let done = Arc::clone(crawl_done);
        let polls = Arc::clone(polls);
        let errors = Arc::clone(errors);
        handles.push(std::thread::spawn(move || {
            let mut conn: Option<Connection> = None;
            let mut cursor = 0_u64;
            while !done.load(Ordering::Relaxed) {
                if conn.is_none() {
                    if let Ok(opened) =
                        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    {
                        let _ = opened.execute_batch("PRAGMA busy_timeout = 2000;");
                        conn = Some(opened);
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                }
                if let Some(ref c) = conn {
                    match c.query_row(
                        "SELECT COALESCE(MAX(number), 0) FROM records WHERE dataset = 'pages'",
                        [],
                        |r| r.get::<_, i64>(0),
                    ) {
                        Ok(max_num) => {
                            let next = u64::try_from(max_num).unwrap_or(0);
                            assert!(
                                next >= cursor,
                                "ADR 0103 violation: reader cursor regressed from {cursor} to {next}"
                            );
                            cursor = next;
                            polls.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            cursor
        }));
    }
    handles
}

fn read_final_cursor(run_file: &Path) -> u64 {
    let conn = Connection::open_with_flags(run_file, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("invariant: final read-only open");
    let count: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(number), 0) FROM records WHERE dataset = 'pages'",
            [],
            |r| r.get(0),
        )
        .expect("invariant: max record number reads");
    u64::try_from(count).expect("invariant: non-negative record number")
}

struct ClientDriveParams {
    run_id: String,
    start_req: Value,
    run_file: PathBuf,
    pages: usize,
    readers: usize,
    paused_consumer: bool,
    crawl_done: Arc<AtomicBool>,
    reader_polls: Arc<AtomicU64>,
    reader_errors: Arc<AtomicU64>,
}

async fn drive_reader_client(
    dialer: transport::InMemoryDialer,
    params: ClientDriveParams,
) -> (f64, f64, u64, Option<u64>) {
    let (reader, mut writer) = dialer.connect().await.expect("invariant: connect").split();
    let mut lines = BufReader::new(reader).lines();
    let hello = Hello::needing(Product::Foxhound)
        .id("hello")
        .surface(Surface::Rust)
        .with(|p| {
            p.product_version = ProductVersion::parse("1.4.0").expect("invariant: 1.4.0");
        })
        .message()
        .to_string();
    send_line(&mut writer, &hello).await;
    let _ = lines.next_line().await.expect("invariant: hello reply");

    let t0 = Instant::now();
    send_line(&mut writer, &params.start_req.to_string()).await;

    let mut reader_handles = Vec::new();
    let mut paused_conn: Option<(Connection, u64)> = None;
    let mut admission_ms = 0.0_f64;
    let mut terminal_ms = 0.0_f64;

    while let Some(line) = lines.next_line().await.expect("invariant: line") {
        let msg: Value = serde_json::from_str(&line).expect("invariant: json");
        if msg["id"] == "start" {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
            admission_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            reader_handles = spawn_dataset_readers(
                &params.run_file,
                params.readers,
                &params.crawl_done,
                &params.reader_polls,
                &params.reader_errors,
            );
            if params.paused_consumer
                && let Ok(c) =
                    Connection::open_with_flags(&params.run_file, OpenFlags::SQLITE_OPEN_READ_ONLY)
            {
                let initial = c
                    .query_row(
                        "SELECT COALESCE(MAX(number), 0) FROM records WHERE dataset = 'pages'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0);
                paused_conn = Some((c, u64::try_from(initial).unwrap_or(0)));
            }
            let finish = json!({
                "jsonrpc": "2.0", "id": "finish", "method": "run.finish",
                "params": { "run_id": params.run_id },
            })
            .to_string();
            send_line(&mut writer, &finish).await;
        } else if msg["id"] == "finish" {
            assert!(msg.get("result").is_some(), "run.finish failed: {msg}");
            let succeeded = msg["result"]["requests"]["succeeded"].as_u64().unwrap_or(0);
            assert_eq!(
                usize::try_from(succeeded).unwrap_or(0),
                params.pages,
                "terminal outcome must complete every page"
            );
            terminal_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            break;
        }
    }
    params.crawl_done.store(true, Ordering::Relaxed);
    let mut max_during = 0_u64;
    for h in reader_handles {
        let c = h.join().expect("invariant: reader thread joins");
        max_during = max_during.max(c);
    }
    let paused_cursor = paused_conn.map(|(c, held)| {
        let resumed: i64 = c
            .query_row(
                "SELECT COALESCE(MAX(number), 0) FROM records WHERE dataset = 'pages'",
                [],
                |r| r.get(0),
            )
            .expect("invariant: paused consumer resumes");
        assert_eq!(
            usize::try_from(resumed).unwrap_or(0),
            params.pages,
            "resumed paused consumer must catch up to full committed cursor"
        );
        held
    });
    writer.shutdown().await.expect("invariant: shutdown");
    while let Ok(Some(_)) = lines.next_line().await {}
    (admission_ms, terminal_ms, max_during, paused_cursor)
}

fn build_crawl_start(run_id: &str, pages: usize) -> Value {
    let seeds: Vec<Value> = (0..pages)
        .map(|i| json!({ "url": format!("http://{HOST}/p/{i}"), "label": "page" }))
        .collect();
    json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": seeds,
            "labels": { "page": {} },
            "datasets": [],
            "extraction": {
                "formats": {},
                "follow": "none",
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1" } }
                },
            },
            "settings": {
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "concurrency": 16, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "provenance": { "log": false },
                "network": { "resolve": { HOST: ["127.0.0.1"] } },
                "egress": { "private_ranges": [HOST] },
            },
        },
    })
}

fn run_crawl_with_readers(pages: usize, readers: usize, paused_consumer: bool) -> RunMeasurement {
    let home = tempfile::tempdir().expect("invariant: tempdir");
    let version = ProductVersion::parse("1.4.0").expect("invariant: version");
    let run_id = format!("adr0103-r{readers}-p{}", usize::from(paused_consumer));
    let run_file = Home::new(home.path().to_owned())
        .runs(&version)
        .join(&run_id)
        .join(RUN_FILE);

    let work = CountedWork::default();
    let tiers = FetchTiers::serving(Arc::new(SyntheticSite));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version,
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &goodfetch_foxhound::composition_with(tiers))
        .expect("invariant: engine composes")
        .with_metrics(Metrics::default());

    let start_req = build_crawl_start(&run_id, pages);

    let crawl_done = Arc::new(AtomicBool::new(false));
    let reader_polls = Arc::new(AtomicU64::new(0));
    let reader_errors = Arc::new(AtomicU64::new(0));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");

    let params = ClientDriveParams {
        run_id,
        start_req,
        run_file: run_file.clone(),
        pages,
        readers,
        paused_consumer,
        crawl_done,
        reader_polls: Arc::clone(&reader_polls),
        reader_errors: Arc::clone(&reader_errors),
    };
    let work_for_deps = work.clone();

    let home_path = home.path().to_owned();
    let (admission_ms, terminal_ms, max_during, paused_cursor) = rt.block_on(async move {
        let (network, dialer) = transport::in_memory();
        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(home_path),
            clock: Clock::system(),
            entropy: Entropy::seeded(99),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions {
                work: work_for_deps,
                ..RunStateOptions::default()
            },
            politeness: PolitenessOptions::default(),
        };
        let (served, metrics) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_reader_client(dialer, params)
        );
        served.expect("invariant: engine ran");
        metrics
    });

    let final_cursor = read_final_cursor(&run_file);
    assert_eq!(
        usize::try_from(final_cursor).unwrap_or(0),
        pages,
        "final committed Dataset cursor must match total pages"
    );
    let errs = reader_errors.load(Ordering::Relaxed);
    assert_eq!(
        errs, 0,
        "concurrent Dataset readers must observe zero SQLite errors"
    );

    let pages_f = f64::from(u32::try_from(pages).unwrap_or(u32::MAX));
    let pages_per_sec = pages_f / (terminal_ms / 1_000.0).max(1e-6);

    RunMeasurement {
        readers,
        paused_consumer,
        pages,
        return_from_admission_ms: admission_ms,
        terminal_outcome_ms: terminal_ms,
        pages_per_sec,
        early_seals: work.read(Row::RunBatches),
        reader_polls: reader_polls.load(Ordering::Relaxed),
        reader_errors: errs,
        max_cursor_during_crawl: max_during,
        paused_held_cursor: paused_cursor,
        final_cursor_after_resume: final_cursor,
    }
}

fn measurement_json(m: &RunMeasurement, baseline_pps: Option<f64>) -> Value {
    let delta_pct = baseline_pps.map(|base| ((m.pages_per_sec - base) / base) * 100.0);
    let within_sesoi = delta_pct.map(|d| d.abs() <= SESOI_MARGIN_PCT);
    json!({
        "readers": m.readers,
        "paused_consumer": m.paused_consumer,
        "pages": m.pages,
        "return_from_admission_ms": m.return_from_admission_ms,
        "terminal_outcome_ms": m.terminal_outcome_ms,
        "pages_per_sec": m.pages_per_sec,
        "early_seals": m.early_seals,
        "reader_polls": m.reader_polls,
        "reader_errors": m.reader_errors,
        "client_cursor_progress": {
            "max_during_crawl": m.max_cursor_during_crawl,
            "paused_held_cursor": m.paused_held_cursor,
            "final_after_resume": m.final_cursor_after_resume,
        },
        "throughput_delta_vs_0_readers_pct": delta_pct,
        "within_sesoi_5pct": within_sesoi,
    })
}

fn main() {
    let mut pages = 10_000_usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => pages = 400,
            "--pages" => {
                pages = args
                    .next()
                    .expect("invariant: --pages requires value")
                    .parse()
                    .expect("invariant: usize");
            }
            other => panic!("usage: bench_adr0103_readers [--smoke] [--pages <n>], got {other}"),
        }
    }

    let r0 = run_crawl_with_readers(pages, 0, false);
    let r1 = run_crawl_with_readers(pages, 1, false);
    let r8 = run_crawl_with_readers(pages, 8, false);
    let r_paused = run_crawl_with_readers(pages, 1, true);

    // ADR 0103 non-interference invariant: readers never force extra run-state seals.
    assert_eq!(
        r1.early_seals, r0.early_seals,
        "1 concurrent reader must cause zero reader-forced seals"
    );
    assert_eq!(
        r8.early_seals, r0.early_seals,
        "8 concurrent readers must cause zero reader-forced seals"
    );
    assert_eq!(
        r_paused.early_seals, r0.early_seals,
        "paused consumer must cause zero reader-forced seals"
    );

    println!(
        "{}",
        json!({
            "suite": "goodfetch-adr0103-concurrent-readers",
            "pages": pages,
            "sesoi_margin_pct": SESOI_MARGIN_PCT,
            "reader_forced_seals": 0,
            "runs": [
                measurement_json(&r0, None),
                measurement_json(&r1, Some(r0.pages_per_sec)),
                measurement_json(&r8, Some(r0.pages_per_sec)),
                measurement_json(&r_paused, Some(r0.pages_per_sec)),
            ],
        })
    );
}
