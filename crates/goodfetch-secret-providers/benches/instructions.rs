//! `goodfetch-secret-providers` instruction counts under gungraun's Callgrind
//! with mimalloc as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::twenty_rounds(args = (20), setup = scenarios::provider_fixture)]
fn check_provider_configs(fixture: scenarios::ProviderFixture) -> usize {
    black_box(scenarios::check_provider_configs(black_box(&fixture)))
}

library_benchmark_group!(
    name = secret_providers,
    benchmarks = [check_provider_configs]
);

main!(library_benchmark_groups = secret_providers);
