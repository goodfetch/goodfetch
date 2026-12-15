//! The page crate's benchmark scenarios (ADR 0071), shared by its Callgrind
//! and DHAT targets, delegating to [`goodfetch_page::bench_api`] so the bench
//! targets link against the library crate instead of compiling internal source
//! files via `#[path]`.

use goodfetch_page::bench_api;
use goodfetch_test_support::runtime;

pub(crate) use bench_api::Blocking;

/// `count` check-and-arm round trips; returns how many found the target ready.
pub(crate) fn check_and_arm(count: usize) -> usize {
    runtime().block_on(bench_api::check_and_arm(count))
}

/// The interception scenario's step 4, its setup, outside the measured work.
pub(crate) fn filter_lists(count: usize) -> (usize, Blocking) {
    (count, bench_api::filter_lists())
}

/// `count` paused requests through the pipeline under `blocking`'s step 4;
/// returns how many it sent on.
pub(crate) fn intercept(count: usize, blocking: &Blocking) -> usize {
    runtime().block_on(bench_api::intercept(count, blocking))
}

/// `count` connections set up through the relay, each closed once its tunnel
/// opened; returns how many opened.
pub(crate) fn relay_connections(count: usize) -> usize {
    runtime().block_on(bench_api::relay_connections(count))
}

/// `mebibytes` MiB forwarded through one tunnel of the relay; returns the
/// bytes the far end read.
pub(crate) fn relay_tunnel(mebibytes: usize) -> usize {
    runtime().block_on(bench_api::relay_tunnel(mebibytes))
}

/// What the terminating scenarios set up outside their measure: the relay's
/// state and its temporary Goodfetch home.
pub(crate) struct Terminated {
    inner: bench_api::Terminated,
    _env: goodfetch_test_support::TestEnv,
}

/// The terminating scenarios' setup.
pub(crate) fn terminated() -> Terminated {
    let env = goodfetch_test_support::TestEnv::new();
    let inner = bench_api::terminated(env.home().to_path_buf());
    Terminated { inner, _env: env }
}

/// `count` terminated connections set up through the relay; returns how many
/// opened.
pub(crate) fn relay_terminated_connections(count: usize, fixture: &Terminated) -> usize {
    runtime().block_on(bench_api::relay_terminated_connections(
        count,
        &fixture.inner,
    ))
}

/// `mebibytes` MiB forwarded through one terminated connection; returns the
/// bytes the site read.
pub(crate) fn relay_terminated_tunnel(mebibytes: usize, fixture: &Terminated) -> usize {
    runtime().block_on(bench_api::relay_terminated_tunnel(
        mebibytes,
        &fixture.inner,
    ))
}
