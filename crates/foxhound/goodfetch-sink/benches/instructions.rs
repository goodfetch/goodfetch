//! `goodfetch-sink` instruction benchmarks under gungraun Callgrind with
//! `MiMalloc` matching shipped Foxhound executables (ADRs 0071, 0140; Spec #4663 / #4705).

use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
use goodfetch_sink::schema::TableSchema;
use goodfetch_sink::{
    Batch, Delivered, DeliveryId, DuckDbSink, Failure, FailureKind, FileDestination, FileProbe,
    FilesConfig, FilesSink, GuaranteeClass, Primitives as _, PutOutcome, RunCopy,
};
use gungraun::prelude::*;
use serde_json::json;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn sample_batch(start_number: u64, size: usize, repeat_keys: bool) -> Batch {
    let records: Vec<Delivered> = (0..size)
        .map(|offset| {
            let n = start_number + u64::try_from(offset).unwrap_or(0);
            let sku = if repeat_keys {
                format!("sku-{}", (offset % 32) + 1)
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
                    "price": f64::from(u32::try_from(offset % 500).unwrap_or(1)) + 0.99,
                    "in_stock": offset % 2 == 0,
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

fn setup_schema_prepare_batch(size: usize) -> (TableSchema, BTreeMap<String, bool>, Batch) {
    let mut schema = TableSchema::default();
    let mut applied = BTreeMap::new();
    let warm = sample_batch(1, 1, true);
    let _ = schema
        .prepare_batch(
            &mut applied,
            &warm,
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
        )
        .expect("invariant: warm schema prepare");
    let steady = sample_batch(2, size, true);
    (schema, applied, steady)
}

fn setup_duckdb_batch(size: usize) -> (DuckDbSink, Batch) {
    let mut sink = DuckDbSink::open(
        ":memory:",
        "products",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .expect("invariant: in-memory duckdb opens");
    let warm = sample_batch(1, 1, false);
    let _ = sink.probe(&warm.run).expect("invariant: probe");
    let _ = sink.write(&warm).expect("invariant: warm write");
    let steady = sample_batch(2, size, false);
    (sink, steady)
}

fn setup_files_batch(size: usize) -> (FilesSink<CountingNullDestination>, Batch) {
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
        Clock::system(),
        CountingNullDestination::default(),
    );
    let batch = sample_batch(1, size, false);
    let _ = sink.probe(&batch.run).expect("invariant: probe");
    (sink, batch)
}

#[library_benchmark]
#[bench::batch_256_upsert_steady(setup = setup_schema_prepare_batch, args = (256))]
fn schema_prepare_batch(
    (mut schema, mut applied, batch): (TableSchema, BTreeMap<String, bool>, Batch),
) -> (usize, usize) {
    let (prepared, changes) = schema
        .prepare_batch(
            &mut applied,
            black_box(&batch),
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
        )
        .expect("invariant: valid benchmark batch");
    black_box((prepared.len(), changes.len()))
}

#[library_benchmark]
#[bench::batch_256_append_steady(setup = setup_duckdb_batch, args = (256))]
fn duckdb_appender_write((mut sink, batch): (DuckDbSink, Batch)) -> usize {
    let _ = sink.write(black_box(&batch)).expect("invariant: write");
    black_box(batch.records.len())
}

#[library_benchmark]
#[bench::batch_256_jsonl_zstd_steady(setup = setup_files_batch, args = (256))]
fn files_streaming_write(
    (mut sink, batch): (FilesSink<CountingNullDestination>, Batch),
) -> (usize, usize) {
    let _ = sink.write(black_box(&batch)).expect("invariant: write");
    let _ = sink.finish(&batch.run).expect("invariant: finish");
    let dest = sink.destination();
    black_box((dest.chunks_written, dest.bytes_written))
}

library_benchmark_group!(
    name = sinks,
    benchmarks = [
        schema_prepare_batch,
        duckdb_appender_write,
        files_streaming_write
    ]
);

main!(library_benchmark_groups = sinks);
