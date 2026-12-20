use std::time::Duration;

use goodfetch_protocol::plugin::Limits;
use rstest::rstest;

use super::{Resource, Rlimit64, process_cpu_time};

/// Each limit's soft and hard rlimits: `cpu_time`'s hard limit is one
/// second past its soft one, so that `SIGXCPU` comes before `SIGKILL`.
#[rstest]
#[case::memory(Resource::Memory, 64 * 1024 * 1024, 64 * 1024 * 1024)]
#[case::cpu_time(Resource::CpuTime, 60, 61)]
#[case::open_files(Resource::OpenFiles, 32, 32)]
fn each_limit_is_its_rlimits_soft_and_hard_value(
    #[case] resource: Resource,
    #[case] soft: u64,
    #[case] hard: u64,
) {
    let limits = Limits {
        memory: 64 * 1024 * 1024,
        cpu_time: 60,
        open_files: 32,
        ..Limits::default()
    };

    assert_eq!(
        resource.limit(&limits, Duration::ZERO),
        Rlimit64 { soft, hard }
    );
}

/// `RLIMIT_CPU` counts cumulative CPU across `execve`, so `limit_self`
/// offsets `cpu_time` by the launcher's consumed CPU rounded half-up at
/// `500ms`: normal runs (`< 500ms`) keep the exact manifest budget while
/// slower instrumented launchers (such as `ASan` debug) do not consume the
/// Plugin's budget before `hello`.
#[rstest]
#[case::zero_ms(1, Duration::ZERO, 1, 2)]
#[case::below_half_second_stays_exact(60, Duration::from_millis(499), 60, 61)]
#[case::at_half_second_rounds_up(1, Duration::from_millis(500), 2, 3)]
#[case::below_one_and_a_half_adds_one(1, Duration::from_millis(1_499), 2, 3)]
#[case::at_one_and_a_half_adds_two(1, Duration::from_millis(1_500), 3, 4)]
#[case::saturates_at_max(u64::MAX, Duration::from_secs(2), u64::MAX, u64::MAX)]
fn cpu_time_limit_offsets_by_launcher_consumed_cpu(
    #[case] cpu_time: u64,
    #[case] consumed: Duration,
    #[case] soft: u64,
    #[case] hard: u64,
) {
    let limits = Limits {
        memory: 64 * 1024 * 1024,
        cpu_time,
        open_files: 32,
        ..Limits::default()
    };

    assert_eq!(
        Resource::CpuTime.limit(&limits, consumed),
        Rlimit64 { soft, hard }
    );
    assert_eq!(
        Resource::Memory.limit(&limits, consumed),
        Rlimit64::both(limits.memory)
    );
    assert_eq!(
        Resource::OpenFiles.limit(&limits, consumed),
        Rlimit64::both(u64::from(limits.open_files))
    );
}

#[test]
fn process_cpu_time_reads_monotonic_clock_process_cputime_id() {
    let before = process_cpu_time();
    let mut acc = 0_u64;
    for i in 0..10_000_u64 {
        acc = acc.wrapping_add(i);
        std::hint::black_box(acc);
    }
    let after = process_cpu_time();
    assert!(after >= before, "before={before:?}, after={after:?}");
}
