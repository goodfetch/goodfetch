//! `goodfetch-schedule` instruction counts under gungraun's Callgrind with
//! mimalloc as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::fifty_expressions(50)]
fn evaluate_cron_expressions(repeats: usize) -> usize {
    black_box(scenarios::evaluate_cron_expressions(black_box(repeats)))
}

library_benchmark_group!(name = schedule, benchmarks = [evaluate_cron_expressions]);

main!(library_benchmark_groups = schedule);
