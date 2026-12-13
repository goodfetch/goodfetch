//! `goodfetch-encoding` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::two_hundred_headers(200)]
fn parse_content_types(repeats: usize) -> usize {
    black_box(scenarios::parse_content_types(black_box(repeats)))
}

#[library_benchmark]
#[bench::hundred_documents(100)]
fn prescan_documents(repeats: usize) -> usize {
    black_box(scenarios::prescan_documents(black_box(repeats)))
}

library_benchmark_group!(
    name = encoding,
    benchmarks = [parse_content_types, prescan_documents]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = encoding
);
