//! `goodfetch-filter-broker` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::two_hundred_filters(scenarios::seeded_broker(200))]
fn reconcile_and_uninstall(fixture: scenarios::BrokerFixture) -> usize {
    black_box(scenarios::reconcile_and_uninstall(black_box(fixture)))
}

library_benchmark_group!(name = filter_broker, benchmarks = [reconcile_and_uninstall]);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = filter_broker
);
