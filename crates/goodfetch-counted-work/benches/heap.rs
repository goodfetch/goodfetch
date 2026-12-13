//! `goodfetch-counted-work` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use goodfetch_counted_work::CountedWork;
use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::twenty_rounds(20)]
fn atomic_counts(rounds: usize) -> u64 {
    black_box(scenarios::atomic_counts(black_box(rounds)))
}

#[library_benchmark]
#[bench::twenty_parses(scenarios::parse_and_select_fixture())]
fn parse_and_select(work: CountedWork) -> usize {
    black_box(scenarios::parse_and_select(black_box(&work), black_box(20)))
}

library_benchmark_group!(
    name = counted_work,
    benchmarks = [atomic_counts, parse_and_select]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = counted_work
);
