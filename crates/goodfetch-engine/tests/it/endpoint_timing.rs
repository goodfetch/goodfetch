//! Constant-time token comparison timing check (ADR 0017, spec #564):
//! separated into `[profile.heavy]` because 4,000 × 64 OS-clock samples are
//! sensitive to machine load under parallel unit-test execution.

use std::hint::black_box;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng as _, SeedableRng as _};
use goodfetch_engine::endpoint::{new_token, same_token};

/// Comparisons each sample times, so one sample outlasts the clock's
/// resolution.
const BATCH: usize = 64;

/// Samples of each kind of guess.
const SAMPLES: usize = 4_000;

/// Above this Welch's t, the two kinds of guess take measurably different
/// times: dudect's threshold for a leak is 4.5, and this one leaves room
/// for a loaded machine, while an early exit gives a t in the hundreds.
const LEAK: f64 = 10.0;

/// How long `BATCH` comparisons of `guess` with `token` take, in
/// nanoseconds.
#[expect(
    clippy::disallowed_methods,
    reason = "the property is the comparison's own run time, which only the OS clock measures"
)]
fn timed(guess: &str, token: &str) -> f64 {
    let started = std::time::Instant::now();
    for _ in 0..BATCH {
        black_box(same_token(black_box(guess), black_box(token)));
    }
    started.elapsed().as_secs_f64() * 1e9
}

/// Welch's t between two samples.
fn welch(first: &[f64], second: &[f64]) -> f64 {
    let moments = |sample: &[f64]| {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a sample's size is far below 2^52"
        )]
        let size = sample.len() as f64;
        let mean = sample.iter().sum::<f64>() / size;
        let variance = sample
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / (size - 1.0);
        (mean, variance / size)
    };
    let ((first_mean, first_error), (second_mean, second_error)) =
        (moments(first), moments(second));
    (first_mean - second_mean) / (first_error + second_error).sqrt()
}

/// A guess that differs from `token` only at byte `at`.
fn differing_at(token: &str, at: usize) -> String {
    let mut bytes = token.as_bytes().to_vec();
    bytes[at] = if bytes[at] == b'0' { b'1' } else { b'0' };
    String::from_utf8(bytes).unwrap()
}

/// A guess sharing no prefix with the token and one sharing all of it but
/// its last letter take as long to refuse: the two kinds, drawn in an order
/// a seed sets so a load on the machine slows both alike, show no
/// difference Welch's t finds, once each kind's slowest tenth, a preempted
/// sample's, is left out.
///
/// Covers: story:4-21
#[test]
fn a_guess_takes_as_long_to_refuse_whatever_prefix_it_shares_with_the_token() {
    let token = new_token().unwrap();
    let guesses = [
        differing_at(&token, 0),
        differing_at(&token, token.len() - 1),
    ];
    // Copy each trial's guess into one reused buffer so the two guess kinds
    // share the same address and cache-line alignment on every measurement.
    let mut scratch = String::with_capacity(token.len());
    let mut order = ChaCha20Rng::seed_from_u64(0x0e4d_9017);
    let mut times: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for guess in &guesses {
        scratch.clear();
        scratch.push_str(guess);
        timed(&scratch, &token);
    }
    while times.iter().any(|kind| kind.len() < SAMPLES) {
        let kind = usize::from(order.next_u32() % 2 == 1);
        if times[kind].len() < SAMPLES {
            scratch.clear();
            scratch.push_str(&guesses[kind]);
            times[kind].push(timed(&scratch, &token));
        }
    }
    for kind in &mut times {
        kind.sort_by(f64::total_cmp);
        kind.truncate(SAMPLES * 9 / 10);
    }

    let t = welch(&times[0], &times[1]);

    assert!(
        t.abs() < LEAK,
        "Welch's t {t} between the two kinds of guess"
    );
}
