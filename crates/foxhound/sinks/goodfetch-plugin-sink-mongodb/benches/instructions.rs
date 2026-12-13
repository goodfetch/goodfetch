//! `goodfetch-plugin-sink-mongodb` instruction benchmarks under gungraun
//! Callgrind with `MiMalloc` matching shipped executables (ADR 0071; Spec #4663 / #4705).

use std::hint::black_box;

use goodfetch_plugin_sink_mongodb::mongo::prepare_batch_documents;
use goodfetch_protocol::foxhound::sink::{SinkPluginDeliverParams, SinkPluginRecord, WriteMode};
use gungraun::prelude::*;
use serde_json::json;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn sample_deliver_params(size: usize, mode: WriteMode) -> SinkPluginDeliverParams {
    let records = (1..=size)
        .map(|i| {
            let n = u64::try_from(i).unwrap_or(1);
            let sku = format!("sku-{}", (i % 32) + 1);
            SinkPluginRecord {
                delivery_id: format!("run-bench/mongo/products/{n}"),
                number: n,
                committed_at: "2026-12-13T00:00:00Z".to_owned(),
                value: json!({
                    "sku": sku,
                    "title": format!("Mongo Product {n}"),
                    "price": f64::from(u32::try_from(i % 500).unwrap_or(1)) + 0.5,
                    "tags": ["foxhound", "mongo"],
                }),
                key: Some(vec![json!(sku)]),
            }
        })
        .collect();
    SinkPluginDeliverParams {
        delivery_id: "run-bench/mongo/products/1".to_owned(),
        run_id: "run-bench".to_owned(),
        run_epoch: 1,
        dataset: "products".to_owned(),
        records,
        write_mode: mode,
        key: Some(vec!["sku".to_owned()]),
        declared_schema: None,
        handler: None,
    }
}

#[library_benchmark]
#[bench::batch_256_upsert_bson(sample_deliver_params(256, WriteMode::Upsert))]
fn prepare_bson_batch(params: SinkPluginDeliverParams) -> (usize, usize) {
    black_box(
        prepare_batch_documents(black_box(&params))
            .expect("invariant: valid benchmark MongoDB batch"),
    )
}

library_benchmark_group!(name = mongodb_sink, benchmarks = prepare_bson_batch);

main!(library_benchmark_groups = mongodb_sink);
