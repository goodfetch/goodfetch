//! `goodfetch-filter-broker` instruction counts under gungraun's Callgrind with
//! mimalloc as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::two_hundred_filters(scenarios::seeded_broker(200))]
fn reconcile_and_uninstall(fixture: scenarios::BrokerFixture) -> usize {
    black_box(scenarios::reconcile_and_uninstall(black_box(fixture)))
}

library_benchmark_group!(name = filter_broker, benchmarks = [reconcile_and_uninstall]);

main!(library_benchmark_groups = filter_broker);
