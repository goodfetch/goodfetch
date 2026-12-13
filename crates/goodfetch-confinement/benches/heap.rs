//! `goodfetch-confinement` heap metrics under gungraun's DHAT with the system
//! allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use goodfetch_confinement::deny_list::Places;
use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::eighty_paths(scenarios::places())]
fn check_deny_list(places: Places) -> usize {
    black_box(scenarios::check_deny_list(
        black_box(&places),
        black_box(80),
    ))
}

#[library_benchmark]
#[bench::thirty_profiles(30)]
fn build_rules_and_profiles(repeats: usize) -> usize {
    black_box(scenarios::build_rules_and_profiles(black_box(repeats)))
}

library_benchmark_group!(
    name = confinement,
    benchmarks = [check_deny_list, build_rules_and_profiles]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = confinement
);
