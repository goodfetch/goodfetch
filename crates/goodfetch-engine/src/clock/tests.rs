//! The test `Clock`: its wall time starts where the test says and moves
//! with Tokio's paused clock, so it is only made on the runtime it runs on.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock (ADR 0059)"
)]

use std::time::{Duration, SystemTime};

use super::{Clock, WallClockControl};

/// 2026-01-05T09:00:00Z.
fn start() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_hours(491_001)
}

#[test]
fn a_paused_clocks_wall_time_starts_at_its_start_and_moves_with_the_paused_clock() {
    let walls = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(start());
        let first = clock.wall();
        clock.sleep(Duration::from_secs(60)).await;
        (first, clock.wall())
    });

    assert_eq!(walls, (start(), start() + Duration::from_secs(60)));
}

/// Made before its runtime, a paused Clock would count the real time until
/// the runtime is built as wall time, a few milliseconds under load.
#[test]
fn a_paused_clock_is_refused_off_a_runtime() {
    let start = start();

    let made = std::panic::catch_unwind(|| Clock::paused(start));

    assert!(made.is_err());
}

/// The Audit log, the Usage ledger and the known certificates write their
/// times at the clock's own precision: the nanosecond, and on Windows, whose
/// system time counts 100 ns, the wall time's last digit.
#[test]
fn a_clocks_timestamp_is_its_wall_time_to_the_nanosecond() {
    let (nanos, expected) = if cfg!(windows) {
        (1_500_000_100, "2026-01-05T09:00:01.5000001Z")
    } else {
        (1_500_000_001, "2026-01-05T09:00:01.500000001Z")
    };
    let timestamp = goodfetch_test_support::runtime()
        .block_on(async { Clock::paused(start() + Duration::from_nanos(nanos)).timestamp() });

    assert_eq!(timestamp.to_string(), expected);
}

/// A Run's points in time and "Needs you" write theirs to the millisecond,
/// a half rounding up.
#[test]
fn a_clocks_point_in_time_is_its_wall_time_to_the_millisecond() {
    let points = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(start() + Duration::from_micros(1_500));
        let now = clock.point_in_time();
        let after = clock.point_in_time_after(Duration::from_micros(499));
        (now, after)
    });

    let two_millis = start() + Duration::from_millis(2);
    assert_eq!(points, (two_millis, two_millis));
}

/// Forward and backward `jump_wall` perturbations move a jumpable paused
/// clock's wall time (and every `Copy` of it) without perturbing its monotonic
/// clock or sibling hosts' clocks (ADR 0060).
#[test]
fn jump_wall_perturbs_wall_time_forward_and_backward_without_moving_monotonic_time() {
    goodfetch_test_support::runtime().block_on(async {
        let (clock_a, clock_a_copy) = {
            let host_a = WallClockControl::new();
            let host_b = WallClockControl::new();
            let clock_a = Clock::paused_with_jump(start(), &host_a);
            let clock_a_copy = clock_a;
            let clock_b = Clock::paused_with_jump(start(), &host_b);
            let mono_before = clock_a.now();

            host_a.jump_wall(5_000);
            assert_eq!(clock_a.wall(), start() + Duration::from_secs(5));
            assert_eq!(clock_a_copy.wall(), start() + Duration::from_secs(5));
            assert_eq!(clock_b.wall(), start());
            assert_eq!(clock_a.now(), mono_before);
            assert_eq!(host_a.offset_millis(), 5_000);

            // Sleep advances monotonic time and both wall clocks by 2 s.
            clock_a.sleep(Duration::from_secs(2)).await;
            assert_eq!(
                clock_a.now().duration_since(mono_before),
                Duration::from_secs(2)
            );
            assert_eq!(clock_a.wall(), start() + Duration::from_secs(7));
            assert_eq!(clock_b.wall(), start() + Duration::from_secs(2));

            // Backward wall jump moves only host A's wall clock backward; monotonic stays at +2 s.
            host_a.jump_wall(-10_000);
            assert_eq!(clock_a.wall(), start() - Duration::from_secs(3));
            assert_eq!(clock_a_copy.wall(), start() - Duration::from_secs(3));
            assert_eq!(clock_b.wall(), start() + Duration::from_secs(2));
            assert_eq!(
                clock_a.now().duration_since(mono_before),
                Duration::from_secs(2)
            );
            assert_eq!(host_a.offset_millis(), -5_000);
            (clock_a, clock_a_copy)
        };

        // Leaving the controller's scope keeps surviving Copy clocks frozen at
        // the last applied offset instead of snapping back to 0.
        assert_eq!(clock_a.wall(), start() - Duration::from_secs(3));
        assert_eq!(clock_a_copy.wall(), start() - Duration::from_secs(3));
        assert!(
            std::mem::size_of::<Clock>() <= 32,
            "Clock grew beyond 32 bytes: {}",
            std::mem::size_of::<Clock>()
        );
    });
}

#[test]
fn is_paused_distinguishes_the_system_clock_from_paused_test_clocks() {
    let flags = goodfetch_test_support::runtime().block_on(async {
        let control = WallClockControl::new();
        (
            Clock::system().is_paused(),
            Clock::paused(start()).is_paused(),
            Clock::paused_with_jump(start(), &control).is_paused(),
        )
    });

    assert_eq!(flags, (false, true, true));
}
