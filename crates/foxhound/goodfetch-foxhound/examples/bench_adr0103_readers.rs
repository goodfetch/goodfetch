//! On-demand 10,000-page ADR 0103 concurrent-reader proof comparing crawl
//! throughput with `0`, `1`, and `8` concurrent `run.records` + `$/credit`
//! Dataset reader streams plus a `0`-credit paused consumer against the fixed
//! `±5%` SESOI equivalence margin (Spec #4663 / Ticket #4707).
//!
//! Guarantees verified on every run:
//! - Exercises `0`, `1`, and `8` concurrent Foxhound `run.records` + `$/credit`
//!   JSON-RPC reader streams and an open `0`-credit `run.records` consumer held
//!   across the entire crawl and resumed cleanly after `run.finish`.
//! - Observes strictly monotonic, gapless committed snapshots (`1..=pages`) and
//!   measures reader-forced run-state seals (`rN.early_seals - r0.early_seals`).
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
    reason = "on-demand ADR 0103 benchmark reads wall-clock Instant (ADR 0071)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

#[path = "support/bench_harness.rs"]
mod bench_harness;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use bench_harness::{hello_line, send_line, sent_html};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::{
    Channel, Dependencies, Engine, Identity,
    clock::Clock,
    entropy::Entropy,
    home::{Home, RunStateLocation},
    metrics::Metrics,
    politeness::PolitenessOptions,
    run_state::RunStateOptions,
    secrets::Keychain,
    tasks::BlockingPolicy,
    transport::{self, Network},
};
use goodfetch_fetch_tier::{FetchTiers, Hop, Reuse, Sending, Sent, Transport};
use goodfetch_protocol::{catalog::Product, connection::ProductVersion};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HOST: &str = "adr0103.test";
const SESOI_MARGIN_PCT: f64 = 5.0;
const INITIAL_CREDITS: u32 = 64;
const REPLENISH_BATCH: u32 = 32;

struct SyntheticSite;

impl Transport for SyntheticSite {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path().to_owned();
        let body = format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
             <body><h1>Page {path}</h1><p>Committed snapshot record for {path}.</p></body></html>"
        );
        Box::pin(std::future::ready(Ok(sent_html(200, body))))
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
    records_streamed: u64,
    reader_errors: u64,
    max_cursor_during_crawl: u64,
    paused_held_cursor: Option<u64>,
    final_cursor_after_resume: u64,
}

struct ClientDriveParams {
    run_id: String,
    start_req: Value,
    pages: usize,
    readers: usize,
    paused_consumer: bool,
}

struct ClientOutcome {
    admission_ms: f64,
    terminal_ms: f64,
    records_streamed: u64,
    reader_errors: u64,
    max_during_crawl: u64,
    paused_held_cursor: Option<u64>,
    final_cursor_after_resume: u64,
}

fn open_records_line(id: &str, run_id: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "run.records",
        "params": { "run_id": run_id, "dataset": "pages" },
    })
    .to_string()
}

fn credit_line(id: &str, credits: u32) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": id, "credits": credits },
    })
    .to_string()
}

struct ReaderClientState {
    expected_pages: u64,
    finish_done: bool,
    active_streams: BTreeSet<String>,
    cursors: BTreeMap<String, u64>,
    received_since_grant: BTreeMap<String, u32>,
    records_streamed: u64,
    reader_errors: u64,
    max_during_crawl: u64,
    paused_held_cursor: Option<u64>,
}

impl ReaderClientState {
    fn new(expected_pages: u64) -> Self {
        Self {
            expected_pages,
            finish_done: false,
            active_streams: BTreeSet::new(),
            cursors: BTreeMap::new(),
            received_since_grant: BTreeMap::new(),
            records_streamed: 0,
            reader_errors: 0,
            max_during_crawl: 0,
            paused_held_cursor: None,
        }
    }

    async fn on_record(&mut self, writer: &mut transport::ConnectionWriter, msg: &Value) {
        let id = msg["params"]["id"]
            .as_str()
            .expect("invariant: $/record id")
            .to_owned();
        let number = msg["params"]["record"]["number"]
            .as_u64()
            .expect("invariant: $/record number");
        if id == "paused" {
            assert!(
                self.finish_done,
                "ADR 0103 flow-control violation: 0-credit paused stream received record {number} before run.finish"
            );
        }
        let prev = self.cursors.get(&id).copied().unwrap_or(0);
        assert_eq!(
            number,
            prev + 1,
            "ADR 0103 violation: reader {id} cursor was not strictly monotonic (prev={prev}, got={number})"
        );
        self.cursors.insert(id.clone(), number);
        self.records_streamed += 1;
        if !self.finish_done {
            self.max_during_crawl = self.max_during_crawl.max(number);
        }
        let since = self.received_since_grant.entry(id.clone()).or_insert(0);
        *since += 1;
        if *since >= REPLENISH_BATCH {
            *since = 0;
            send_line(writer, &credit_line(&id, REPLENISH_BATCH)).await;
        }
    }

    async fn open_readers(
        &mut self,
        writer: &mut transport::ConnectionWriter,
        params: &ClientDriveParams,
    ) {
        for i in 0..params.readers {
            let reader_id = format!("reader-{i}");
            send_line(writer, &open_records_line(&reader_id, &params.run_id)).await;
            send_line(writer, &credit_line(&reader_id, INITIAL_CREDITS)).await;
            self.active_streams.insert(reader_id);
        }
        if params.paused_consumer {
            // Open a real `run.records` stream with 0 credits so Foxhound
            // holds the paused consumer open across the entire crawl.
            send_line(writer, &open_records_line("paused", &params.run_id)).await;
            self.active_streams.insert("paused".to_owned());
        }
    }
}

async fn drive_reader_client(
    dialer: transport::InMemoryDialer,
    params: ClientDriveParams,
) -> ClientOutcome {
    let (reader, mut writer) = dialer.connect().await.expect("invariant: connect").split();
    let mut lines = BufReader::new(reader).lines();
    send_line(&mut writer, &hello_line()).await;
    let _ = lines.next_line().await.expect("invariant: hello reply");

    let expected_pages = u64::try_from(params.pages).expect("invariant: pages fits u64");
    let t0 = Instant::now();
    send_line(&mut writer, &params.start_req.to_string()).await;

    let mut admission_ms = 0.0_f64;
    let mut terminal_ms = 0.0_f64;
    let mut state = ReaderClientState::new(expected_pages);

    while let Some(line) = lines.next_line().await.expect("invariant: line") {
        let msg: Value = serde_json::from_str(&line).expect("invariant: json");
        if msg.get("method").and_then(Value::as_str) == Some("$/record") {
            state.on_record(&mut writer, &msg).await;
            continue;
        }
        let Some(id) = msg.get("id").and_then(Value::as_str) else {
            continue;
        };
        if id == "start" {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
            admission_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            state.open_readers(&mut writer, &params).await;
            let finish = json!({
                "jsonrpc": "2.0",
                "id": "finish",
                "method": "run.finish",
                "params": { "run_id": params.run_id },
            })
            .to_string();
            send_line(&mut writer, &finish).await;
        } else if id == "finish" {
            assert!(msg.get("result").is_some(), "run.finish failed: {msg}");
            let succeeded = msg["result"]["requests"]["succeeded"].as_u64().unwrap_or(0);
            assert_eq!(
                succeeded, expected_pages,
                "terminal outcome must complete every page"
            );
            terminal_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            state.finish_done = true;
            if params.paused_consumer {
                let held = state.cursors.get("paused").copied().unwrap_or(0);
                assert_eq!(
                    held, 0,
                    "0-credit paused stream must hold cursor at 0 until resumed after run.finish"
                );
                state.paused_held_cursor = Some(held);
                send_line(&mut writer, &credit_line("paused", INITIAL_CREDITS)).await;
            }
            if state.active_streams.is_empty() {
                break;
            }
        } else if state.active_streams.remove(id) {
            if msg.get("error").is_some() {
                state.reader_errors += 1;
            } else {
                let final_seen = state.cursors.get(id).copied().unwrap_or(0);
                assert_eq!(
                    final_seen, state.expected_pages,
                    "reader stream {id} must drain every committed record (saw {final_seen}/{expected_pages})"
                );
            }
            if state.finish_done && state.active_streams.is_empty() {
                break;
            }
        }
    }

    let final_cursor_after_resume = if params.paused_consumer {
        state.cursors.get("paused").copied().unwrap_or(0)
    } else if params.readers > 0 {
        state.cursors.values().copied().min().unwrap_or(0)
    } else {
        expected_pages
    };

    writer.shutdown().await.expect("invariant: shutdown");
    while let Ok(Some(_)) = lines.next_line().await {}

    ClientOutcome {
        admission_ms,
        terminal_ms,
        records_streamed: state.records_streamed,
        reader_errors: state.reader_errors,
        max_during_crawl: state.max_during_crawl,
        paused_held_cursor: state.paused_held_cursor,
        final_cursor_after_resume,
    }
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
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");

    let params = ClientDriveParams {
        run_id,
        start_req,
        pages,
        readers,
        paused_consumer,
    };
    let work_for_deps = work.clone();
    let home_path = home.path().to_owned();
    let outcome = rt.block_on(async move {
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
        let (served, outcome) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_reader_client(dialer, params)
        );
        served.expect("invariant: engine ran");
        outcome
    });

    assert_eq!(
        usize::try_from(outcome.final_cursor_after_resume).unwrap_or(0),
        pages,
        "final committed Dataset cursor must match total pages"
    );
    assert_eq!(
        outcome.reader_errors, 0,
        "concurrent run.records streams must observe zero JSON-RPC errors"
    );
    let expected_stream_count = readers + usize::from(paused_consumer);
    assert_eq!(
        outcome.records_streamed,
        u64::try_from(expected_stream_count * pages).unwrap_or(0),
        "every opened run.records stream must receive every committed record"
    );

    let pages_f = f64::from(u32::try_from(pages).unwrap_or(u32::MAX));
    let pages_per_sec = pages_f / (outcome.terminal_ms / 1_000.0).max(1e-6);

    RunMeasurement {
        readers,
        paused_consumer,
        pages,
        return_from_admission_ms: outcome.admission_ms,
        terminal_outcome_ms: outcome.terminal_ms,
        pages_per_sec,
        early_seals: work.read(Row::RunBatches),
        records_streamed: outcome.records_streamed,
        reader_errors: outcome.reader_errors,
        max_cursor_during_crawl: outcome.max_during_crawl,
        paused_held_cursor: outcome.paused_held_cursor,
        final_cursor_after_resume: outcome.final_cursor_after_resume,
    }
}

fn measurement_json(
    m: &RunMeasurement,
    baseline_pps: Option<f64>,
    baseline_early_seals: Option<u64>,
) -> Value {
    let delta_pct = baseline_pps.map(|base| ((m.pages_per_sec - base) / base) * 100.0);
    let within_sesoi = delta_pct.map(|d| d.abs() <= SESOI_MARGIN_PCT);
    let forced_seals = baseline_early_seals.map(|base| m.early_seals.saturating_sub(base));
    json!({
        "readers": m.readers,
        "paused_consumer": m.paused_consumer,
        "pages": m.pages,
        "return_from_admission_ms": m.return_from_admission_ms,
        "terminal_outcome_ms": m.terminal_outcome_ms,
        "pages_per_sec": m.pages_per_sec,
        "early_seals": m.early_seals,
        "reader_forced_seals": forced_seals,
        "records_streamed": m.records_streamed,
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

    let r1_forced = r1.early_seals.saturating_sub(r0.early_seals);
    let r8_forced = r8.early_seals.saturating_sub(r0.early_seals);
    let paused_forced = r_paused.early_seals.saturating_sub(r0.early_seals);
    let reader_forced_seals = r1_forced.max(r8_forced).max(paused_forced);

    // ADR 0103 non-interference invariant: concurrent `run.records` readers
    // never force extra run-state seals above the 0-reader baseline.
    assert_eq!(
        reader_forced_seals, 0,
        "concurrent run.records readers must cause zero reader-forced seals (r0={}, r1={}, r8={}, paused={})",
        r0.early_seals, r1.early_seals, r8.early_seals, r_paused.early_seals
    );

    println!(
        "{}",
        json!({
            "suite": "goodfetch-adr0103-concurrent-readers",
            "pages": pages,
            "sesoi_margin_pct": SESOI_MARGIN_PCT,
            "reader_forced_seals": reader_forced_seals,
            "runs": [
                measurement_json(&r0, None, None),
                measurement_json(&r1, Some(r0.pages_per_sec), Some(r0.early_seals)),
                measurement_json(&r8, Some(r0.pages_per_sec), Some(r0.early_seals)),
                measurement_json(&r_paused, Some(r0.pages_per_sec), Some(r0.early_seals)),
            ],
        })
    );
}
