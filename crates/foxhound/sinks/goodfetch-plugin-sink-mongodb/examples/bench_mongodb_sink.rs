//! On-demand MongoDB Sink plugin throughput benchmark (Spec #4663 / Ticket #4705).
//!
//! Exercises the real `goodfetch-plugin-sink-mongodb` BSON document preparation
//! across `Append`, `Upsert`, and `History` write modes plus its ADR 0033
//! stdio JSON-RPC `hello` / `$/ping` protocol framing over an in-memory duplex
//! pipe.
//!
//! Usage:
//!   `cargo run --release -p goodfetch-plugin-sink-mongodb --example bench_mongodb_sink -- --smoke`
//!   `cargo run --release -p goodfetch-plugin-sink-mongodb --example bench_mongodb_sink -- --records 5000`
#![expect(
    clippy::disallowed_methods,
    reason = "on-demand wall-clock benchmark reads Instant::now and CLI args"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints a JSON summary to stdout"
)]

use std::sync::Arc;
use std::time::Instant;

use goodfetch_plugin_sink_mongodb::mongo::{
    DEFAULT_TARGET, MongoBackend, MongoConfig, prepare_batch_documents,
};
use goodfetch_plugin_sink_mongodb::protocol;
use goodfetch_protocol::foxhound::sink::{SinkPluginDeliverParams, SinkPluginRecord, WriteMode};
use goodfetch_protocol::plugin::PLUGIN_PROTOCOL;
use secrecy::SecretString;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn parse_records() -> (usize, usize) {
    let mut records = 1_000_usize;
    let mut batch_size = 256_usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                records = 256;
                batch_size = 64;
            }
            "--records" => {
                if let Some(v) = args.next()
                    && let Ok(n) = v.parse::<usize>()
                {
                    records = n.max(1);
                }
            }
            "--batch-size" => {
                if let Some(v) = args.next()
                    && let Ok(n) = v.parse::<usize>()
                {
                    batch_size = n.max(1);
                }
            }
            _ => {}
        }
    }
    (records, batch_size)
}

fn build_batch(size: usize, mode: WriteMode) -> SinkPluginDeliverParams {
    let records = (1..=size)
        .map(|i| {
            let n = u64::try_from(i).unwrap_or(1);
            let sku = format!("sku-{}", (i % 64) + 1);
            SinkPluginRecord {
                delivery_id: format!("bench-run/mongo/products/{n}"),
                number: n,
                committed_at: "2026-12-13T00:00:00Z".to_owned(),
                value: json!({
                    "sku": sku,
                    "title": format!("Item {n}"),
                    "price": f64::from(u32::try_from(i % 1000).unwrap_or(1)) + 0.25,
                    "nested": { "rank": i, "active": true },
                }),
                key: Some(vec![json!(sku)]),
            }
        })
        .collect();
    SinkPluginDeliverParams {
        delivery_id: "bench-run/mongo/products/1".to_owned(),
        run_id: "bench-run".to_owned(),
        run_epoch: 1,
        dataset: "products".to_owned(),
        records,
        write_mode: mode,
        key: Some(vec!["sku".to_owned()]),
        declared_schema: None,
        handler: None,
    }
}

fn bench_mode(records: usize, batch_size: usize, mode: WriteMode) -> (f64, usize, usize) {
    let batch = build_batch(batch_size, mode);
    let iterations = records.div_ceil(batch_size);
    let started = Instant::now();
    let mut docs = 0_usize;
    let mut bson_bytes = 0_usize;
    for _ in 0..iterations {
        let (c, b) = prepare_batch_documents(&batch).expect("invariant: valid batch");
        docs += c;
        bson_bytes += b;
    }
    (started.elapsed().as_secs_f64() * 1000.0, docs, bson_bytes)
}

fn main() {
    let (records, batch_size) = parse_records();
    let (append_ms, append_docs, append_bytes) = bench_mode(records, batch_size, WriteMode::Append);
    let (upsert_ms, upsert_docs, upsert_bytes) = bench_mode(records, batch_size, WriteMode::Upsert);
    let (hist_ms, hist_docs, hist_bytes) = bench_mode(records, batch_size, WriteMode::History);

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");
    let (rpc_ms, rpc_replies) = rt.block_on(async {
        let backend = Arc::new(MongoBackend::new(MongoConfig {
            uri: SecretString::from("mongodb://127.0.0.1:27017/goodfetch".to_owned()),
            database: Some("goodfetch".to_owned()),
            target: DEFAULT_TARGET.to_owned(),
        }));
        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, mut client_out) = tokio::io::duplex(64 * 1024);

        let started = Instant::now();
        let ping_count = 32_usize;
        let peer_driver = async move {
            let hello = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{{\"protocol\":\"{PLUGIN_PROTOCOL}\"}}}}\n"
            );
            client_in
                .write_all(hello.as_bytes())
                .await
                .expect("invariant: write hello");
            for id in 2..=(ping_count + 1) {
                let line = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"$/ping\",\"params\":{{}}}}\n"
                );
                client_in
                    .write_all(line.as_bytes())
                    .await
                    .expect("invariant: write ping");
            }
            drop(client_in);
            let mut out = String::new();
            client_out
                .read_to_string(&mut out)
                .await
                .expect("invariant: read replies");
            out
        };
        let (serve_res, out) = tokio::join!(
            protocol::serve_stdio(server_in, server_out, backend),
            peer_driver
        );
        serve_res.expect("invariant: serve_stdio completes cleanly");
        let replies = out.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(replies, ping_count + 1);
        (started.elapsed().as_secs_f64() * 1000.0, replies)
    });

    println!(
        "{}",
        json!({
            "suite": "goodfetch-plugin-sink-mongodb",
            "records": records,
            "batch_size": batch_size,
            "bson_prepare_append": { "ms": append_ms, "docs": append_docs, "bytes": append_bytes },
            "bson_prepare_upsert": { "ms": upsert_ms, "docs": upsert_docs, "bytes": upsert_bytes },
            "bson_prepare_history": { "ms": hist_ms, "docs": hist_docs, "bytes": hist_bytes },
            "stdio_jsonrpc_roundtrip": { "ms": rpc_ms, "replies": rpc_replies },
        })
    );
}
