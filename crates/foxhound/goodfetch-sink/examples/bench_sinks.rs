//! On-demand built-in Sink throughput benchmark (Spec #4663 / Ticket #4705).
//!
//! Covers:
//! - PostgreSQL / Supabase batched `UNNEST` planning (plus optional live
//!   `--postgres-dsn` delivery),
//! - DuckDB native `Appender` delivery (`append` and `upsert` with duplicate keys),
//! - `FilesSink` streaming JSONL+Zstd and CSV encoding,
//! - `Driver::deliver_with` zero-clone `Arc<[Delivered]>` + `AdaptiveConcurrency`
//!   delivery throughput over a real SQLite run file.
//!
//! Usage:
//!   `cargo run --release -p goodfetch-sink --example bench_sinks -- --smoke`
//!   `cargo run --release -p goodfetch-sink --example bench_sinks -- --records 5000`
#![expect(
    clippy::disallowed_methods,
    reason = "on-demand wall-clock benchmark reads Instant::now and CLI args"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints a JSON summary to stdout"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
use goodfetch_sink::schema::TableSchema;
use goodfetch_sink::{
    Batch, Delivered, DeliveryId, Driver, DuckDbSink, Failure, FailureKind, FileDestination,
    FileProbe, FilesConfig, FilesSink, GuaranteeClass, Primitives, Probe, PutOutcome, RunCopy,
    SqliteSink, Status, Written, plan_steady_state_batch,
};
use rusqlite::Connection;
use serde_json::json;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct Config {
    records: usize,
    batch_size: usize,
    postgres_dsn: Option<String>,
}

fn parse_args() -> Config {
    let mut cfg = Config {
        records: 1_000,
        batch_size: 256,
        postgres_dsn: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                cfg.records = 256;
                cfg.batch_size = 64;
            }
            "--records" => {
                if let Some(val) = args.next()
                    && let Ok(n) = val.parse::<usize>()
                {
                    cfg.records = n.max(1);
                }
            }
            "--batch-size" => {
                if let Some(val) = args.next()
                    && let Ok(n) = val.parse::<usize>()
                {
                    cfg.batch_size = n.max(1);
                }
            }
            "--postgres-dsn" => {
                cfg.postgres_dsn = args.next();
            }
            _ => {}
        }
    }
    cfg
}

fn build_run_file(records: usize) -> Connection {
    let conn = Connection::open_in_memory().expect("invariant: in-memory sqlite");
    for statement in goodfetch_dataset::TABLES.statements {
        conn.execute_batch(statement).expect("invariant: schema");
    }
    let tx = conn.unchecked_transaction().expect("invariant: tx");
    {
        let mut insert = tx
            .prepare_cached(
                "INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
                 VALUES (?1, ?2, 'bench-req', 'https://bench.test/products', '2026-12-13T00:00:00Z', ?3, NULL, '{\"request_id\":\"bench-req\"}')",
            )
            .expect("invariant: insert stmt");
        for i in 1..=records {
            let sku = format!("sku-{}", (i % 64) + 1);
            let val = json!({
                "sku": sku,
                "title": format!("Benchmark item {i}"),
                "price": f64::from(u32::try_from(i % 1000).unwrap_or(1)) + 0.5,
                "tags": ["bench", "foxhound"],
            });
            insert
                .execute((
                    "products",
                    i64::try_from(i).unwrap_or(i64::MAX),
                    val.to_string(),
                ))
                .expect("invariant: insert row");
        }
    }
    tx.commit().expect("invariant: tx commit");
    conn
}

#[derive(Default)]
struct CountingDestination {
    parts: usize,
    chunks: usize,
    bytes: usize,
}

impl FileDestination for CountingDestination {
    type Error = String;

    fn probe(&mut self, _run: &RunCopy) -> Result<FileProbe, Self::Error> {
        Ok(FileProbe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            next_parts: BTreeMap::new(),
            superseded_by: None,
        })
    }

    fn put_part(
        &mut self,
        _key: &str,
        bytes: Vec<u8>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        self.parts += 1;
        self.chunks += 1;
        self.bytes += bytes.len();
        Ok(PutOutcome::Written)
    }

    fn put_part_chunks(
        &mut self,
        _key: &str,
        chunks: Vec<Bytes>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        self.parts += 1;
        self.chunks += chunks.len();
        self.bytes += chunks.iter().map(Bytes::len).sum::<usize>();
        Ok(PutOutcome::Written)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::Transient, error)
    }
}

struct NoopPrimitives;

impl Primitives for NoopPrimitives {
    type Error = Failure;

    fn probe(&mut self, _run: &RunCopy) -> Result<Probe, Failure> {
        Ok(Probe {
            class: GuaranteeClass::Keyed,
            delivered: BTreeMap::new(),
        })
    }

    fn write(&mut self, _batch: &Batch) -> Result<Written, Failure> {
        Ok(Written::Delivered)
    }

    fn map_failure(&self, error: Failure) -> Failure {
        error
    }
}

fn bench_duckdb(run_file: &Connection, cfg: &Config) -> (f64, u64) {
    let sink = DuckDbSink::open(
        ":memory:",
        "products",
        WriteMode::Upsert,
        SchemaContract::Evolve,
        false,
    )
    .expect("invariant: duckdb opens");
    let mut driver = Driver::new(
        "duckdb_bench",
        sink,
        RunCopy {
            run_id: "bench-duck".to_owned(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    )
    .with_batch_records(cfg.batch_size)
    .keyed(Some(vec!["sku".to_owned()]));
    let started = Instant::now();
    assert_eq!(
        driver.deliver(run_file).expect("invariant: sink deliver"),
        Status::Complete
    );
    (
        started.elapsed().as_secs_f64() * 1000.0,
        driver.delivered_count(),
    )
}

fn bench_files(run_file: &Connection, cfg: &Config, format: ExportFormat) -> (f64, usize, usize) {
    let clock = Clock::system();
    let files_cfg = FilesConfig {
        format,
        compression: ExportCompression::Zstd,
        max_records: cfg.records.max(1),
        max_bytes: 64 * 1024 * 1024,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(
        "files_bench",
        "bench",
        files_cfg,
        clock,
        CountingDestination::default(),
    );
    let mut driver = Driver::new(
        "files_bench",
        sink,
        RunCopy {
            run_id: "bench-files".to_owned(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    )
    .with_clock(clock)
    .with_batch_records(cfg.batch_size);
    let started = Instant::now();
    assert_eq!(
        driver.deliver(run_file).expect("invariant: sink deliver"),
        Status::Complete
    );
    assert_eq!(driver.finish(), Status::Complete);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let dest = driver.into_sink();
    (
        elapsed_ms,
        dest.destination().chunks,
        dest.destination().bytes,
    )
}

fn bench_sqlite(run_file: &Connection, cfg: &Config) -> (f64, u64) {
    let conn = Connection::open_in_memory().expect("invariant: sqlite sink");
    let sink = SqliteSink::new(conn, "products");
    let mut driver = Driver::new(
        "sqlite_bench",
        sink,
        RunCopy {
            run_id: "bench-sqlite".to_owned(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    )
    .with_batch_records(cfg.batch_size);
    let started = Instant::now();
    assert_eq!(
        driver.deliver(run_file).expect("invariant: sink deliver"),
        Status::Complete
    );
    (
        started.elapsed().as_secs_f64() * 1000.0,
        driver.delivered_count(),
    )
}

fn bench_postgres_plan(cfg: &Config) -> (f64, u64, usize) {
    let batch = Batch {
        run: RunCopy {
            run_id: "bench-pg".to_owned(),
            run_epoch: 1,
        },
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from(
            (1..=cfg.batch_size)
                .map(|i| {
                    let n = u64::try_from(i).unwrap_or(1);
                    let sku = format!("sku-{}", (i % 32) + 1);
                    Delivered {
                        delivery_id: DeliveryId::new("bench-pg", "pg", "products", n),
                        number: n,
                        committed_at: "2026-12-13T00:00:00Z".to_owned(),
                        value: json!({ "sku": sku, "price": i64::try_from(i).unwrap_or(0) }),
                        key: Some(json!([sku])),
                    }
                })
                .collect::<Vec<_>>(),
        ),
    };
    let mut schema = TableSchema::default();
    let mut applied = BTreeMap::new();
    let _ = plan_steady_state_batch(
        "products",
        WriteMode::Upsert,
        SchemaContract::Evolve,
        false,
        &mut schema,
        &mut applied,
        &batch,
    )
    .expect("invariant: warm plan");
    let batches = cfg.records.div_ceil(cfg.batch_size);
    let started = Instant::now();
    let mut last_rt = 0_u64;
    let mut last_rows = 0_usize;
    for _ in 0..batches {
        let plan = plan_steady_state_batch(
            "products",
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
            &mut schema,
            &mut applied,
            &batch,
        )
        .expect("invariant: steady plan");
        last_rt = plan.round_trips;
        last_rows = plan.deduplicated_rows;
    }
    (started.elapsed().as_secs_f64() * 1000.0, last_rt, last_rows)
}

fn bench_driver_deliver_with(
    rt: &tokio::runtime::Runtime,
    run_file: &Connection,
    cfg: &Config,
) -> (f64, u64, usize) {
    rt.block_on(async {
        let mut driver = Driver::new(
            "driver_bench",
            NoopPrimitives,
            RunCopy {
                run_id: "bench-driver".to_owned(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .with_clock(Clock::system())
        .with_batch_records(cfg.batch_size)
        .with_concurrency(4, 16);
        let started = Instant::now();
        let status = driver
            .deliver_with(run_file, |batch| async move {
                debug_assert!(Arc::strong_count(&batch.records) >= 2);
                Ok(Written::Delivered)
            })
            .await
            .expect("invariant: deliver_with");
        assert_eq!(status, Status::Complete);
        (
            started.elapsed().as_secs_f64() * 1000.0,
            driver.delivered_count(),
            driver.concurrency_limit(),
        )
    })
}

fn main() {
    let cfg = parse_args();
    let run_file = build_run_file(cfg.records);

    let (duck_ms, duck_count) = bench_duckdb(&run_file, &cfg);
    let (jsonl_ms, jsonl_chunks, jsonl_bytes) = bench_files(&run_file, &cfg, ExportFormat::Jsonl);
    let (csv_ms, csv_chunks, csv_bytes) = bench_files(&run_file, &cfg, ExportFormat::Csv);
    let (sqlite_ms, sqlite_count) = bench_sqlite(&run_file, &cfg);
    let (pg_plan_ms, pg_rt, pg_dedup_rows) = bench_postgres_plan(&cfg);

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");
    let (driver_ms, driver_delivered, final_concurrency) =
        bench_driver_deliver_with(&rt, &run_file, &cfg);

    let live_pg_rt = cfg.postgres_dsn.as_deref().map(|dsn| {
        rt.block_on(async {
            let dsn = dsn.to_owned();
            let batch_size = cfg.batch_size;
            let count = cfg.records;
            tokio::task::spawn_blocking(move || {
                let live_file = build_run_file(count);
                let sink = goodfetch_sink::PostgresSink::new(
                    &dsn,
                    "bench_sinks_live",
                    WriteMode::Upsert,
                    SchemaContract::Evolve,
                    false,
                )
                .expect("valid live postgres dsn");
                let mut driver = Driver::new(
                    "pg_live",
                    sink,
                    RunCopy {
                        run_id: "bench-pg-live".to_owned(),
                        run_epoch: 1,
                    },
                    vec!["products".to_owned()],
                )
                .with_batch_records(batch_size)
                .keyed(Some(vec!["sku".to_owned()]));
                assert_eq!(
                    driver
                        .deliver(&live_file)
                        .expect("invariant: live pg deliver"),
                    Status::Complete
                );
                driver.into_sink().last_batch_round_trips()
            })
            .await
            .expect("live postgres bench")
        })
    });

    println!(
        "{}",
        json!({
            "suite": "goodfetch-sink",
            "records": cfg.records,
            "batch_size": cfg.batch_size,
            "driver_deliver_with": {
                "ms": driver_ms,
                "delivered": driver_delivered,
                "concurrency_limit": final_concurrency,
            },
            "duckdb_appender_upsert": {
                "ms": duck_ms,
                "delivered": duck_count,
            },
            "files_streaming_jsonl_zstd": {
                "ms": jsonl_ms,
                "chunks": jsonl_chunks,
                "bytes": jsonl_bytes,
            },
            "files_streaming_csv_zstd": {
                "ms": csv_ms,
                "chunks": csv_chunks,
                "bytes": csv_bytes,
            },
            "sqlite_sink": {
                "ms": sqlite_ms,
                "delivered": sqlite_count,
            },
            "postgres_batch_plan": {
                "ms": pg_plan_ms,
                "round_trips_per_batch": pg_rt,
                "deduplicated_rows": pg_dedup_rows,
                "live_round_trips_per_batch": live_pg_rt,
            },
        })
    );
}
