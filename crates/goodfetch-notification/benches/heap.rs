//! `goodfetch-notification` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::two_hundred_events(200)]
fn event_ids_and_matching(repeats: usize) -> usize {
    black_box(scenarios::event_ids_and_matching(black_box(repeats)))
}

#[library_benchmark]
#[bench::hundred_turns(100)]
fn rate_limit_turns(destinations: usize) -> usize {
    black_box(scenarios::rate_limit_turns(black_box(destinations)))
}

library_benchmark_group!(
    name = notification,
    benchmarks = [event_ids_and_matching, rate_limit_turns]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = notification
);
