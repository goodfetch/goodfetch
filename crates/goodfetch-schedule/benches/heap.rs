//! `goodfetch-schedule` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::fifty_expressions(50)]
fn evaluate_cron_expressions(repeats: usize) -> usize {
    black_box(scenarios::evaluate_cron_expressions(black_box(repeats)))
}

library_benchmark_group!(name = schedule, benchmarks = [evaluate_cron_expressions]);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = schedule
);
