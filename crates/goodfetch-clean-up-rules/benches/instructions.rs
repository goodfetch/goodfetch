//! `goodfetch-clean-up-rules` instruction counts under gungraun's Callgrind
//! with mimalloc as the global allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::five_hundred_requests(args = (500), setup = scenarios::match_fixture)]
fn match_requests(fixture: scenarios::MatchFixture) -> usize {
    black_box(scenarios::match_requests(black_box(&fixture)))
}

#[library_benchmark]
#[bench::twenty_sections_with_clutter(args = (20), setup = scenarios::removal_fixture)]
fn remove_elements(fixture: scenarios::RemovalFixture) -> usize {
    black_box(scenarios::remove_elements(black_box(&fixture)))
}

library_benchmark_group!(
    name = clean_up_rules,
    benchmarks = [match_requests, remove_elements]
);

main!(library_benchmark_groups = clean_up_rules);
