//! `goodfetch-collie-client` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::hundred_deliveries(scenarios::webhook_fixture())]
fn verify_webhooks(fixture: scenarios::WebhookFixture) -> usize {
    black_box(scenarios::verify_webhooks(
        black_box(&fixture),
        black_box(100),
    ))
}

#[library_benchmark]
#[bench::twenty_schemas(20)]
fn build_schemas(repeats: usize) -> usize {
    black_box(scenarios::build_schemas(black_box(repeats)))
}

library_benchmark_group!(
    name = collie_client,
    benchmarks = [verify_webhooks, build_schemas]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = collie_client
);
