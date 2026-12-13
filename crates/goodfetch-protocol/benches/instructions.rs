//! `goodfetch-protocol` instruction counts under gungraun's Callgrind with
//! mimalloc as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::hundred_envelopes(100)]
fn jsonrpc_round_trips(repeats: usize) -> usize {
    black_box(scenarios::jsonrpc_round_trips(black_box(repeats)))
}

#[library_benchmark]
#[bench::hundred_contracts(100)]
fn parse_contracts(repeats: usize) -> usize {
    black_box(scenarios::parse_contracts(black_box(repeats)))
}

library_benchmark_group!(
    name = protocol,
    benchmarks = [jsonrpc_round_trips, parse_contracts]
);

main!(library_benchmark_groups = protocol);
