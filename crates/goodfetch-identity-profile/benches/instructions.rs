//! `goodfetch-identity-profile` instruction counts under gungraun's Callgrind
//! with mimalloc as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::fifty_profiles(scenarios::fixture())]
fn generate_and_refresh(fixture: scenarios::ProfileFixture) -> usize {
    black_box(scenarios::generate_and_refresh(
        black_box(&fixture),
        black_box(50),
    ))
}

library_benchmark_group!(name = identity_profile, benchmarks = [generate_and_refresh]);

main!(library_benchmark_groups = identity_profile);
