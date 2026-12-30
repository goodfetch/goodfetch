//! Realistic on-demand Dataset benchmarks covering JSON Schema validation and
//! Parquet + Arrow IPC columnar export on multi-thousand-record Datasets
//! (Spec #4663 / Ticket #4706).
//!
//! Commits with `index: false` to stay focused on JSON Schema validation and
//! columnar export without duplicating the FTS5 commit investigation (#4440).
//!
//! Run smoke check (2,000 records):
//!   `cargo run -p goodfetch-dataset --example bench_dataset_export -- --smoke`
//! Run full workload (10,000 records):
//!   `cargo run --release -p goodfetch-dataset --example bench_dataset_export`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness measures wall-clock Instant and configures SQLite WAL pragmas (ADR 0071)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::time::Instant;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_dataset::{Committing, Datasets, ExportOptions, TABLES, commit, write_export};
use goodfetch_engine::mask::Masks;
use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::provenance::RecordProvenance;
use goodfetch_protocol::point_in_time;
use rusqlite::Connection;
use serde_json::{Value, json};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const COMMIT_BATCH: usize = 500;

fn parse_records_arg() -> usize {
    let mut args = std::env::args().skip(1);
    let mut records = 10_000_usize;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => records = 2_000,
            "--records" => {
                let raw = args.next().expect("invariant: --records requires count");
                records = raw.parse().expect("invariant: --records must be usize");
            }
            other => {
                panic!("usage: bench_dataset_export [--smoke] [--records <n>], got {other}");
            }
        }
    }
    records
}

fn product_schema() -> Value {
    json!({
        "type": "object",
        "required": ["sku", "title", "price_cents", "currency", "in_stock", "category", "url"],
        "additionalProperties": false,
        "properties": {
            "sku": { "type": "string", "minLength": 4, "maxLength": 32 },
            "title": { "type": "string", "minLength": 1 },
            "price_cents": { "type": "integer", "minimum": 0 },
            "rating": { "type": "number", "minimum": 0.0, "maximum": 5.0 },
            "currency": { "type": "string", "enum": ["USD", "EUR", "GBP"] },
            "in_stock": { "type": "boolean" },
            "category": { "type": "string", "enum": ["books", "electronics", "home", "garden"] },
            "url": { "type": "string", "pattern": "^https://" },
            "tags": {
                "type": "array",
                "items": { "type": "string" },
                "maxItems": 8
            }
        }
    })
}

fn make_record(n: usize) -> Value {
    const CURRENCIES: [&str; 3] = ["USD", "EUR", "GBP"];
    const CATEGORIES: [&str; 4] = ["books", "electronics", "home", "garden"];
    let rating = 3.0 + f64::from(u32::try_from(n % 20).unwrap_or(0)) * 0.1;
    json!({
        "sku": format!("SKU-{n:07}"),
        "title": format!("Catalogue Item #{n} — Édition Spéciale"),
        "price_cents": 499 + (n % 50_000),
        "rating": rating,
        "currency": CURRENCIES[n % CURRENCIES.len()],
        "in_stock": !n.is_multiple_of(5),
        "category": CATEGORIES[n % CATEGORIES.len()],
        "url": format!("https://catalog.bench.test/items/{n}"),
        "tags": ["featured", CATEGORIES[n % CATEGORIES.len()], "v1"],
    })
}

fn bench_exports(conn: &Connection, record_count: usize) -> Value {
    let t_parquet = Instant::now();
    let parquet_bytes = write_export(
        conn,
        "products",
        ExportFormat::Parquet,
        ExportOptions::of("products"),
        ExportCompression::None,
    )
    .expect("invariant: Parquet export succeeds");
    let parquet_ms = t_parquet.elapsed().as_secs_f64() * 1_000.0;
    assert!(
        parquet_bytes.starts_with(b"PAR1") && parquet_bytes.ends_with(b"PAR1"),
        "Parquet export must emit valid PAR1 magic header and footer"
    );

    let t_arrow = Instant::now();
    let arrow_bytes = write_export(
        conn,
        "products",
        ExportFormat::ArrowIpc,
        ExportOptions::of("products"),
        ExportCompression::None,
    )
    .expect("invariant: Arrow IPC export succeeds");
    let arrow_ms = t_arrow.elapsed().as_secs_f64() * 1_000.0;
    assert!(
        !arrow_bytes.is_empty(),
        "Arrow IPC export must emit non-empty IPC payload"
    );

    let t_jsonl = Instant::now();
    let jsonl_bytes = write_export(
        conn,
        "products",
        ExportFormat::Jsonl,
        ExportOptions::of("products"),
        ExportCompression::None,
    )
    .expect("invariant: JSONL export succeeds");
    let jsonl_ms = t_jsonl.elapsed().as_secs_f64() * 1_000.0;
    let jsonl_text = std::str::from_utf8(&jsonl_bytes).expect("invariant: UTF-8 JSONL");
    assert_eq!(
        jsonl_text.lines().count(),
        record_count,
        "JSONL export must contain one line per Record"
    );

    json!({
        "parquet": { "bytes": parquet_bytes.len(), "ms": parquet_ms },
        "arrow_ipc": { "bytes": arrow_bytes.len(), "ms": arrow_ms },
        "jsonl": { "bytes": jsonl_bytes.len(), "ms": jsonl_ms },
    })
}

fn main() {
    let record_count = parse_records_arg();
    let dir = tempfile::tempdir().expect("invariant: dataset tempdir");
    let db_path = dir.path().join("dataset.sqlite");
    let conn = Connection::open(&db_path).expect("invariant: open dataset db");
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
        .expect("invariant: WAL pragmas");
    for statement in TABLES.statements {
        conn.execute_batch(statement)
            .expect("invariant: dataset tables created");
    }

    let work = CountedWork::default();
    let declaration = DatasetDeclaration {
        name: "products".to_owned(),
        schema: Some(product_schema()),
        key: vec!["sku".to_owned()],
    };
    let datasets = Datasets::declare(&[declaration]).expect("invariant: schema compiles");
    datasets
        .record(&conn)
        .expect("invariant: declaration recorded");

    let values: Vec<Value> = (0..record_count).map(make_record).collect();
    let raw_records: Vec<RecordData> = values
        .iter()
        .map(|v| RecordData::of(v).expect("invariant: JSON encodes"))
        .collect();

    let t_validate = Instant::now();
    let mut checked_batches = Vec::with_capacity(record_count.div_ceil(COMMIT_BATCH));
    for chunk in raw_records.chunks(COMMIT_BATCH) {
        let checked = datasets
            .check_pushed("products", chunk.to_vec(), &work)
            .expect("invariant: valid records pass JSON Schema validation");
        checked_batches.push(checked);
    }
    let validate_ms = t_validate.elapsed().as_secs_f64() * 1_000.0;
    let validations = work.read(Row::RecordValidations);
    assert_eq!(
        usize::try_from(validations).unwrap_or(0),
        record_count,
        "every Record must be validated exactly once"
    );

    let at =
        point_in_time::from_rfc3339("2026-12-13T00:00:00Z").expect("invariant: RFC 3339 timestamp");
    let masks = Masks::new();
    let t_commit = Instant::now();
    for (batch_idx, checked) in checked_batches.iter().enumerate() {
        let tx = conn.unchecked_transaction().expect("invariant: commit tx");
        let id = format!("batch-{batch_idx}");
        let provenance = RecordProvenance {
            request_id: id.clone(),
            tier: None,
            encoding: None,
            origin: None,
            clean_up_rules: None,
            wall: None,
            payment: None,
            certificate_exception: None,
            robots_txt: None,
            purpose: None,
            site_preferences: None,
            value_transforms: Vec::new(),
            unread_fields: Vec::new(),
        };
        commit(
            &tx,
            Committing {
                request_id: &id,
                url: "https://catalog.bench.test/items",
                at: &at,
                provenance: &provenance,
                masks: &masks,
                work: &work,
                index: false,
            },
            checked,
        )
        .expect("invariant: batch commits");
        tx.commit().expect("invariant: commit tx finishes");
    }
    let commit_ms = t_commit.elapsed().as_secs_f64() * 1_000.0;

    let exports = bench_exports(&conn, record_count);
    println!(
        "{}",
        json!({
            "suite": "goodfetch-dataset-export",
            "records": record_count,
            "schema_validations": validations,
            "validate_ms": validate_ms,
            "commit_no_fts_ms": commit_ms,
            "exports": exports,
        })
    );
}
