//! `goodfetch-saved-file` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::two_hundred_paths(200)]
fn check_paths(repeats: usize) -> usize {
    black_box(scenarios::check_paths(black_box(repeats)))
}

#[library_benchmark]
#[bench::two_hundred_failures(200)]
fn classify_failures(repeats: usize) -> usize {
    black_box(scenarios::classify_failures(black_box(repeats)))
}

library_benchmark_group!(
    name = saved_file,
    benchmarks = [check_paths, classify_failures]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = saved_file
);
