//! `goodfetch-notification` instruction counts under gungraun's Callgrind with
//! mimalloc as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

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

main!(library_benchmark_groups = notification);
