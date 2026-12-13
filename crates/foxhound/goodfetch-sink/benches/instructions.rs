//! `goodfetch-sink` instruction benchmarks under gungraun Callgrind with
//! `MiMalloc` matching shipped Foxhound executables (ADRs 0071, 0140; Spec #4663 / #4705).
#![expect(
    clippy::disallowed_methods,
    reason = "instruction benchmark harness builds bounded in-memory inputs on a deterministic clock"
)]

use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
use goodfetch_sink::schema::TableSchema;
use goodfetch_sink::{
    Batch, Delivered, DeliveryId, DuckDbSink, Failure, FailureKind, FileDestination, FileProbe,
    FilesConfig, FilesSink, GuaranteeClass, Primitives as _, PutOutcome, RunCopy,
    plan_steady_state_batch,
};
use gungraun::prelude::*;
use serde_json::json;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn sample_batch(size: usize, repeat_keys: bool) -> Batch {
    let records: Vec<Delivered> = (1..=size)
        .map(|i| {
            let n = u64::try_from(i).unwrap_or(1);
            let sku = if repeat_keys {
                format!("sku-{}", (i % 32) + 1)
            } else {
                format!("sku-{n}")
            };
            Delivered {
                delivery_id: DeliveryId::new("bench-run", "sink", "products", n),
                number: n,
                committed_at: "2026-12-13T00:00:00Z".to_owned(),
                value: json!({
                    "sku": sku,
                    "title": format!("Product {n}"),
                    "price": f64::from(u32::try_from(i % 500).unwrap_or(1)) + 0.99,
                    "in_stock": i % 2 == 0,
                }),
                key: Some(json!([sku])),
            }
        })
        .collect();
    Batch {
        run: RunCopy {
            run_id: "bench-run".to_owned(),
            run_epoch: 1,
        },
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from(records),
    }
}

#[derive(Default)]
struct CountingNullDestination {
    chunks_written: usize,
    bytes_written: usize,
}

impl FileDestination for CountingNullDestination {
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
        self.chunks_written += 1;
        self.bytes_written += bytes.len();
        Ok(PutOutcome::Written)
    }

    fn put_part_chunks(
        &mut self,
        _key: &str,
        chunks: Vec<Bytes>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        self.chunks_written += chunks.len();
        self.bytes_written += chunks.iter().map(Bytes::len).sum::<usize>();
        Ok(PutOutcome::Written)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::Transient, error)
    }
}

#[library_benchmark]
#[bench::batch_256_upsert_dedup(sample_batch(256, true))]
fn postgres_batch_plan(batch: Batch) -> (u64, usize) {
    let mut schema = TableSchema::default();
    let mut applied = BTreeMap::new();
    let plan = plan_steady_state_batch(
        "products",
        WriteMode::Upsert,
        SchemaContract::Evolve,
        false,
        &mut schema,
        &mut applied,
        black_box(&batch),
    )
    .expect("invariant: valid benchmark batch");
    black_box((plan.round_trips, plan.deduplicated_rows))
}

#[library_benchmark]
#[bench::batch_256_append(sample_batch(256, false))]
fn duckdb_appender_write(batch: Batch) -> usize {
    let mut sink = DuckDbSink::open(
        ":memory:",
        "products",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .expect("invariant: in-memory duckdb opens");
    let _ = sink.probe(&batch.run).expect("invariant: probe");
    let _ = sink.write(black_box(&batch)).expect("invariant: write");
    black_box(batch.records.len())
}

#[library_benchmark]
#[bench::batch_256_jsonl_zstd(sample_batch(256, false))]
fn files_streaming_write(batch: Batch) -> (usize, usize) {
    let clock = Clock::paused(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let config = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::Zstd,
        max_records: 10_000,
        max_bytes: 16 * 1024 * 1024,
        ..FilesConfig::default()
    };
    let mut sink = FilesSink::new(
        "lake",
        "bench",
        config,
        clock,
        CountingNullDestination::default(),
    );
    let _ = sink.probe(&batch.run).expect("invariant: probe");
    let _ = sink.write(black_box(&batch)).expect("invariant: write");
    let _ = sink.finish(&batch.run).expect("invariant: finish");
    let dest = sink.destination();
    black_box((dest.chunks_written, dest.bytes_written))
}

library_benchmark_group!(
    name = sinks,
    benchmarks = [
        postgres_batch_plan,
        duckdb_appender_write,
        files_streaming_write
    ]
);

main!(library_benchmark_groups = sinks);
