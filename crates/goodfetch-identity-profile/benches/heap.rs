//! `goodfetch-identity-profile` heap metrics under gungraun's DHAT with the
//! system allocator (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::fifty_profiles(scenarios::fixture())]
fn generate_and_refresh(fixture: scenarios::ProfileFixture) -> usize {
    black_box(scenarios::generate_and_refresh(
        black_box(&fixture),
        black_box(50),
    ))
}

library_benchmark_group!(name = identity_profile, benchmarks = [generate_and_refresh]);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = identity_profile
);
