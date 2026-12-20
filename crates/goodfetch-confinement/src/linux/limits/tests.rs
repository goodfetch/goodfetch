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
/// offsets `cpu_time` by the launcher's consumed CPU rounded up to whole
/// seconds (`ceil`): the Plugin always keeps at least its full manifest
/// `cpu_time` budget (zero budget theft even at `490ms` on `cpu_time = 1`)
/// and strictly less than one extra second of slack.
#[rstest]
#[case::zero(1, Duration::ZERO, 1, 2)]
#[case::one_nanosecond_rounds_up(1, Duration::from_nanos(1), 2, 3)]
#[case::sub_half_second_preserves_full_budget(1, Duration::from_millis(490), 2, 3)]
#[case::at_half_second_rounds_up(1, Duration::from_millis(500), 2, 3)]
#[case::just_below_one_second_adds_one(60, Duration::from_millis(999), 61, 62)]
#[case::exact_one_second_adds_one(1, Duration::from_secs(1), 2, 3)]
#[case::just_above_one_second_adds_two(1, Duration::new(1, 1), 3, 4)]
#[case::saturates_at_max(u64::MAX, Duration::from_secs(2), u64::MAX, u64::MAX)]
#[case::duration_max_saturates(1, Duration::MAX, u64::MAX, u64::MAX)]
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

    let applied = Resource::CpuTime.limit(&limits, consumed);
    assert_eq!(applied, Rlimit64 { soft, hard });
    if let Some(budget_end) = consumed.checked_add(Duration::from_secs(cpu_time))
        && applied.soft < u64::MAX
    {
        let soft_duration = Duration::from_secs(applied.soft);
        assert!(
            soft_duration >= budget_end,
            "plugin budget stolen: soft={soft_duration:?} < consumed({consumed:?}) + budget({cpu_time}s)"
        );
        assert!(
            soft_duration < budget_end.saturating_add(Duration::from_secs(1)),
            "offset exceeds tightest 1s ceiling: soft={soft_duration:?}, budget_end={budget_end:?}"
        );
        assert_eq!(applied.hard, applied.soft.saturating_add(1));
    }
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
