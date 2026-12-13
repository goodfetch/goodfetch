//! `goodfetch-cdp` instruction counts under gungraun's Callgrind with mimalloc
//! as the global allocator, matching shipped executables (ADR 0071).

mod scenarios;

use std::hint::black_box;

use gungraun::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[library_benchmark]
#[bench::thousand_frames(scenarios::framed_payload(1_000))]
fn frame_messages(payload: Vec<u8>) -> usize {
    black_box(scenarios::frame_messages(black_box(&payload)))
}

#[library_benchmark]
#[bench::two_hundred_round_trips(200)]
fn command_round_trips(count: usize) -> usize {
    black_box(scenarios::command_round_trips(black_box(count)))
}

#[library_benchmark]
#[bench::five_hundred_events_four_subscribers(500, 4)]
fn event_fanout(events: usize, subscribers: usize) -> usize {
    black_box(scenarios::event_fanout(
        black_box(events),
        black_box(subscribers),
    ))
}

library_benchmark_group!(
    name = cdp,
    benchmarks = [frame_messages, command_round_trips, event_fanout]
);

main!(library_benchmark_groups = cdp);
