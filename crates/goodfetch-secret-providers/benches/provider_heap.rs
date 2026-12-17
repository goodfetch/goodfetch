//! `goodfetch-secret-providers` heap metrics under gungraun's DHAT with the
//! system allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::twenty_rounds(args = (20), setup = scenarios::provider_fixture)]
fn check_provider_configs(fixture: scenarios::ProviderFixture) -> usize {
    black_box(scenarios::check_provider_configs(black_box(&fixture)))
}

library_benchmark_group!(
    name = secret_providers,
    benchmarks = [check_provider_configs]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = secret_providers
);
