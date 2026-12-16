use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use rstest::rstest;

use super::{
    CpuSet, DEFAULT_FUZZ_DEEP_TOTAL_SECS, DEFAULT_FUZZ_QUICK_TARGET_SECS,
    DEFAULT_MIN_TWO_LANE_MEM_GIB, DemandDowngradeEvent, FALLBACK_FUZZ_TARGET_COUNT, FuzzScope,
    Lane, LaneMOverride, MemoryHighLimit, PerfScope, PhaseExecOutput, PhaseRunner, PlanInput,
    ResolvedNodeGrant, ResourceProbe, ResourceSample, ScheduleMode, T3NodeSpec,
    T3ScheduledExecutor, VetoOutcome, VetoPolicy, VetoTracker, base_fuzz_target_seconds,
    build_t3_plan, constrained_target_cpus, default_lane_m_count, discover_fuzz_target_count,
    estimate_phase_duration_from_timings, execute_t3_plan, fuzz_runs_shared_single_round,
    legacy_serial_phases, parse_hundredths, parse_mem_available_gib,
    parse_psi_some_avg10_hundredths, populate_phase_env, render_plan, resolve_runtime_grant,
    scale_fuzz_target_seconds, scale_lane_m_timeout_seconds, should_hold_fuzz_run_for_constrained,
    try_discover_fuzz_target_count,
};
use crate::gate::dag::{
    DagNode, ExclusiveToken, FailureClass, FatalGateError, HaltKind, RawExecutionResult,
    RecordStatus, ResourceDemand, StepExecutionRequest, TokenPool,
};
use crate::gate::t3_common::T3Mode;

fn base_input(cpus: usize, schedule: ScheduleMode) -> PlanInput {
    PlanInput {
        mode: T3Mode::QuietWindow,
        requested_schedule: schedule,
        fuzz_mode: FuzzScope::Deep,
        perf_mode: PerfScope::Full,
        universe: CpuSet::zero_to(cpus).unwrap(),
        mem_available_gib: 120,
        min_two_lane_mem_gib: DEFAULT_MIN_TWO_LANE_MEM_GIB,
        cgroup_cpuset_available: true,
        cgroup_unavailable_reason: None,
        lane_m_override: None,
        lane_t_memory_high: MemoryHighLimit::Unbounded,
        lane_m_memory_high: MemoryHighLimit::Unbounded,
        caller_fuzz_target_seconds: None,
        caller_fuzz_seconds: None,
        fuzz_target_count: FALLBACK_FUZZ_TARGET_COUNT,
        global_timeout_override_s: None,
        per_phase_timeout_overrides_s: BTreeMap::new(),
        slice: "goodfetch-gate.slice".to_owned(),
    }
}

#[rstest]
#[case::c8(8, ScheduleMode::Serial, None, None, false)]
#[case::c12(12, ScheduleMode::Lanes, Some("0-7"), Some("8-11"), false)]
#[case::c16(16, ScheduleMode::Lanes, Some("0-11"), Some("12-15"), false)]
#[case::c24(24, ScheduleMode::Lanes, Some("0-17"), Some("18-23"), false)]
#[case::c32(32, ScheduleMode::Lanes, Some("0-23"), Some("24-31"), false)]
#[case::c48(48, ScheduleMode::Lanes, Some("0-35"), Some("36-47"), false)]
#[case::c64(64, ScheduleMode::Lanes, Some("0-47"), Some("48-63"), false)]
fn proportional_lanes_split(
    #[case] cpus: usize,
    #[case] expected_effective: ScheduleMode,
    #[case] expected_t: Option<&str>,
    #[case] expected_m: Option<&str>,
    #[case] expected_fold: bool,
) {
    let plan = build_t3_plan(&base_input(cpus, ScheduleMode::Lanes)).unwrap();
    assert_eq!(plan.effective_schedule, expected_effective);
    assert_eq!(plan.fold_active, expected_fold);
    if let (Some(t), Some(m)) = (expected_t, expected_m) {
        let split = plan.split.as_ref().expect("expected lane split");
        assert_eq!(split.lane_t.format_spec(), t);
        assert_eq!(split.lane_m.format_spec(), m);
        assert!(split.lane_t.is_disjoint(&split.lane_m));
        assert_eq!(split.lane_t.len() + split.lane_m.len(), cpus);
        assert_eq!(split.lane_m.len(), default_lane_m_count(cpus));
    } else {
        assert!(plan.split.is_none());
        assert_ne!(plan.fallback_notes.len(), 0);
    }
}

#[rstest]
#[case::c8(8, ScheduleMode::Serial, false, None, None, None, false)]
#[case::c12(12, ScheduleMode::Lanes, false, None, None, None, false)]
#[case::c16(
    16,
    ScheduleMode::LanesFold,
    true,
    Some("0-7"),
    Some("8-15"),
    Some(1200),
    false
)]
#[case::c24(
    24,
    ScheduleMode::LanesFold,
    true,
    Some("0-7"),
    Some("8-23"),
    Some(1800),
    false
)]
#[case::c32(
    32,
    ScheduleMode::LanesFold,
    true,
    Some("0-7"),
    Some("8-31"),
    Some(2400),
    true
)]
#[case::c48(
    48,
    ScheduleMode::LanesFold,
    true,
    Some("0-7"),
    Some("8-47"),
    Some(3600),
    false
)]
#[case::c64(
    64,
    ScheduleMode::LanesFold,
    true,
    Some("0-7"),
    Some("8-63"),
    Some(3600),
    false
)]
fn proportional_lanes_fold_split_and_deep_scaling(
    #[case] cpus: usize,
    #[case] expected_effective: ScheduleMode,
    #[case] expected_fold: bool,
    #[case] expected_constrained: Option<&str>,
    #[case] expected_fuzz: Option<&str>,
    #[case] expected_fuzz_secs: Option<u64>,
    #[case] expected_single_round: bool,
) {
    let plan = build_t3_plan(&base_input(cpus, ScheduleMode::LanesFold)).unwrap();
    assert_eq!(plan.effective_schedule, expected_effective);
    assert_eq!(plan.fold_active, expected_fold);
    if expected_fold {
        let split = plan.split.as_ref().unwrap();
        let fc = split.fold_constrained.as_ref().unwrap();
        let ff = split.fold_fuzz.as_ref().unwrap();
        assert_eq!(fc.format_spec(), expected_constrained.unwrap());
        assert_eq!(ff.format_spec(), expected_fuzz.unwrap());
        assert!(fc.is_disjoint(ff));
        assert_eq!(fc.len() + ff.len(), cpus);
        let fuzz_node = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();
        assert_eq!(fuzz_node.fuzz_target_seconds, expected_fuzz_secs);
        assert_eq!(fuzz_node.fuzz_allow_single_round, expected_single_round);
        if expected_single_round {
            let scaled = fuzz_node.fuzz_target_seconds.unwrap();
            let fuzz_cores = u64::try_from(cpus - 8).unwrap();
            let ref_cpus = u64::try_from(cpus.min(FALLBACK_FUZZ_TARGET_COUNT)).unwrap();
            let base = base_fuzz_target_seconds(
                FuzzScope::Deep,
                cpus,
                FALLBACK_FUZZ_TARGET_COUNT,
                None,
                None,
            )
            .unwrap();
            let total_cpu_s = base * ref_cpus;
            assert!(scaled * fuzz_cores >= total_cpu_s);
            assert!((scaled - 1) * fuzz_cores < total_cpu_s);
        }
    } else if cpus >= 12 {
        assert!(
            plan.fallback_notes
                .iter()
                .any(|n| n.contains("fuzz-run fold"))
        );
    }
}

#[rstest]
#[case::c16_quick(16, DEFAULT_FUZZ_QUICK_TARGET_SECS, true, 600)]
#[case::c20_deep_dedicated(20, 1800, true, 1800)]
#[case::c24_quick(24, DEFAULT_FUZZ_QUICK_TARGET_SECS, true, 600)]
#[case::c32_quick(32, DEFAULT_FUZZ_QUICK_TARGET_SECS, true, 800)]
#[case::c32_deep(32, 1800, true, 2400)]
#[case::c32_custom(32, 900, true, 1200)]
#[case::c32_deep_no_single_round(32, 1800, false, 1800)]
#[case::c36_deep_shared(36, 1800, true, 2122)]
#[case::c48_quick(48, DEFAULT_FUZZ_QUICK_TARGET_SECS, true, 600)]
#[case::c64_quick(64, DEFAULT_FUZZ_QUICK_TARGET_SECS, true, 600)]
fn fuzz_target_seconds_ceil_invariant(
    #[case] total_cpus: usize,
    #[case] base_secs: u64,
    #[case] allow_single_round: bool,
    #[case] expected_secs: u64,
) {
    let fuzz_cpus = total_cpus - 8;
    let scaled = scale_fuzz_target_seconds(
        base_secs,
        total_cpus,
        fuzz_cpus,
        FALLBACK_FUZZ_TARGET_COUNT,
        allow_single_round,
    );
    assert_eq!(scaled, expected_secs);
    if fuzz_runs_shared_single_round(fuzz_cpus, FALLBACK_FUZZ_TARGET_COUNT, allow_single_round) {
        let ref_cpus = u64::try_from(total_cpus.min(FALLBACK_FUZZ_TARGET_COUNT)).unwrap();
        let lhs = scaled * u64::try_from(fuzz_cpus).unwrap();
        let rhs = base_secs * ref_cpus;
        assert!(lhs >= rhs, "lost CPU-seconds: {lhs} < {rhs}");
        assert!(
            (scaled - 1) * u64::try_from(fuzz_cpus).unwrap() < rhs,
            "over-scaled by >= 1s: {scaled}"
        );
    } else {
        assert_eq!(scaled, base_secs, "dedicated-core rounds must not inflate");
    }
}

#[test]
fn low_ram_32c_fold_disables_single_round_oversub_and_does_not_inflate_share() {
    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.mem_available_gib = 32;
    let plan = build_t3_plan(&input).unwrap();
    assert!(plan.fold_active);
    let fuzz = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();
    assert!(!fuzz.fuzz_allow_single_round);
    assert_eq!(
        fuzz.fuzz_target_seconds,
        Some(DEFAULT_FUZZ_DEEP_TOTAL_SECS / 2)
    );
}

#[test]
fn non_zero_offset_granted_cpuset_splits_without_hardcoding() {
    let mut input = base_input(16, ScheduleMode::LanesFold);
    input.universe = CpuSet::parse("16-31").unwrap();
    input.fuzz_mode = FuzzScope::Quick;
    let plan = build_t3_plan(&input).unwrap();
    let split = plan.split.as_ref().unwrap();
    assert_eq!(split.lane_t.format_spec(), "16-27");
    assert_eq!(split.lane_m.format_spec(), "28-31");
    assert_eq!(
        split.fold_constrained.as_ref().unwrap().format_spec(),
        "16-23"
    );
    assert_eq!(split.fold_fuzz.as_ref().unwrap().format_spec(), "24-31");
    let fuzz = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();
    assert!(!fuzz.fuzz_allow_single_round);
    assert_eq!(
        fuzz.fuzz_target_seconds,
        Some(DEFAULT_FUZZ_QUICK_TARGET_SECS)
    );
}

#[test]
fn replay_mode_does_not_scale_fuzz_target_seconds() {
    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.fuzz_mode = FuzzScope::Replay;
    let plan = build_t3_plan(&input).unwrap();
    assert!(plan.fold_active);
    let fuzz = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();
    assert_eq!(fuzz.fuzz_target_seconds, None);
}

#[test]
fn fuzz_off_pre_skips_fuzz_nodes_and_disables_fold() {
    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.fuzz_mode = FuzzScope::Off;
    let plan = build_t3_plan(&input).unwrap();
    assert!(!plan.fold_active);
    let build = plan.nodes.iter().find(|n| n.name == "fuzz-build").unwrap();
    let run = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();
    assert!(build.pre_skipped_reason.is_some());
    assert!(run.pre_skipped_reason.is_some());
}

#[rstest]
#[case::quiet_window(T3Mode::QuietWindow)]
#[case::disjoint_cores(T3Mode::DisjointCores)]
fn serial_plan_matches_exact_legacy_order(#[case] mode: T3Mode) {
    let mut input = base_input(32, ScheduleMode::Serial);
    input.mode = mode;
    let plan = build_t3_plan(&input).unwrap();
    let names: Vec<&str> = plan.nodes.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, legacy_serial_phases(mode));
    assert_eq!(plan.effective_schedule, ScheduleMode::Serial);
    assert!(render_plan(&plan).contains("effective_schedule=serial"));
}

#[test]
fn fallbacks_to_serial_on_low_memory_or_missing_cgroup_delegation() {
    let mut low_mem = base_input(32, ScheduleMode::Lanes);
    low_mem.mem_available_gib = DEFAULT_MIN_TWO_LANE_MEM_GIB - 1;
    let plan_mem = build_t3_plan(&low_mem).unwrap();
    assert_eq!(plan_mem.effective_schedule, ScheduleMode::Serial);
    assert!(plan_mem.fallback_notes[0].contains("MemAvailable="));

    let mut no_cg = base_input(32, ScheduleMode::LanesFold);
    no_cg.cgroup_cpuset_available = false;
    no_cg.cgroup_unavailable_reason = Some("no user bus".to_owned());
    let plan_cg = build_t3_plan(&no_cg).unwrap();
    assert_eq!(plan_cg.effective_schedule, ScheduleMode::Serial);
    assert!(plan_cg.fallback_notes[0].contains("no user bus"));
}

#[test]
fn lane_m_override_count_and_explicit_range_validated() {
    let mut input = base_input(32, ScheduleMode::Lanes);
    input.lane_m_override = Some(LaneMOverride::parse("12").unwrap());
    let plan = build_t3_plan(&input).unwrap();
    assert_eq!(plan.split.as_ref().unwrap().lane_m.format_spec(), "20-31");
    assert_eq!(plan.split.as_ref().unwrap().lane_t.format_spec(), "0-19");

    input.lane_m_override = Some(LaneMOverride::parse("0-3,28-31").unwrap());
    let plan2 = build_t3_plan(&input).unwrap();
    assert_eq!(
        plan2.split.as_ref().unwrap().lane_m.format_spec(),
        "0-3,28-31"
    );
    assert_eq!(plan2.split.as_ref().unwrap().lane_t.format_spec(), "4-27");

    // Overlapping override in lanes-fold adds explicit dependency on perf so cpusets never collide.
    let mut overlap = base_input(16, ScheduleMode::LanesFold);
    overlap.lane_m_override = Some(LaneMOverride::parse("10").unwrap());
    let plan3 = build_t3_plan(&overlap).unwrap();
    let cs = plan3
        .nodes
        .iter()
        .find(|n| n.name == "constrained-shuffled")
        .unwrap();
    assert!(cs.depends_on.iter().any(|d| d == "perf"));

    assert!(LaneMOverride::parse("0").is_err());
    assert!(LaneMOverride::parse("8-4").is_err());
    input.lane_m_override = Some(LaneMOverride::Count(32));
    assert!(build_t3_plan(&input).is_err());
}

#[rstest]
#[case::max("max", MemoryHighLimit::Unbounded, "infinity", "max")]
#[case::infinity("infinity", MemoryHighLimit::Unbounded, "infinity", "max")]
#[case::numeric("96", MemoryHighLimit::Gib(96), "96G", "96G")]
#[case::with_suffix("112G", MemoryHighLimit::Gib(112), "112G", "112G")]
fn memory_high_parsing_and_systemd_rendering(
    #[case] raw: &str,
    #[case] expected: MemoryHighLimit,
    #[case] systemd_val: &str,
    #[case] display_val: &str,
) {
    let parsed = MemoryHighLimit::parse(raw, "TEST_VAR").unwrap();
    assert_eq!(parsed, expected);
    assert_eq!(parsed.systemd_value(), systemd_val);
    assert_eq!(parsed.display_value(), display_val);
}

#[rstest]
#[case::c4(4, 2)]
#[case::c8(8, 4)]
#[case::c12(12, 6)]
#[case::c16(16, 8)]
#[case::c24(24, 8)]
#[case::c32(32, 8)]
#[case::c64(64, 8)]
fn constrained_target_cpus_avoids_double_halving(
    #[case] host_cpus: usize,
    #[case] expected: usize,
) {
    assert_eq!(constrained_target_cpus(host_cpus), expected);
}

#[rstest]
#[case::c32(32, 6000, 6000)]
#[case::c24(24, 6000, 7000)]
#[case::c16(16, 6000, 9000)]
#[case::c12(12, 6000, 11000)]
#[case::c8(8, 6000, 15000)]
#[case::c4(4, 6000, 24000)]
#[case::c2_clamped(2, 6000, 24000)]
fn lane_m_timeout_scales_smoothly_below_32_cores(
    #[case] granted: usize,
    #[case] base: u64,
    #[case] expected: u64,
) {
    assert_eq!(scale_lane_m_timeout_seconds(base, granted), expected);
}

#[test]
fn parsers_handle_meminfo_and_psi_avg10() {
    let meminfo =
        "MemTotal:       128792436 kB\nMemFree:        50000000 kB\nMemAvailable:   123398368 kB\n";
    assert_eq!(parse_mem_available_gib(meminfo), Some(117));
    let psi = "some avg10=4.28 avg60=1.50 avg300=0.10 total=9999\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
    assert_eq!(parse_psi_some_avg10_hundredths(psi), Some(428));
    assert_eq!(parse_hundredths("20"), Some(2000));
    assert_eq!(parse_hundredths("12.5"), Some(1250));
    assert_eq!(parse_hundredths("invalid"), None);
}

#[test]
fn veto_tracker_defers_concurrent_and_admits_once_alone_or_cleared() {
    let plan = build_t3_plan(&base_input(32, ScheduleMode::Lanes)).unwrap();
    let perf = plan.nodes.iter().find(|n| n.name == "perf").unwrap();
    let policy = VetoPolicy {
        mem_headroom_gib: 8,
        psi_memory_max_hundredths: 2000,
        min_free_disk_gb: 65,
        max_wait: Duration::from_secs(600),
    };
    let mut tracker = VetoTracker::new(policy);

    // 94 GiB free on / passes perf (expected growth 6 GiB -> requires 71 GiB, NOT 65 + 50 steady-state!).
    let healthy = ResourceSample {
        mem_available_gib: Some(40),
        lane_psi_some_avg10_hundredths: Some(428),
        free_root_disk_gb: Some(94),
        free_target_disk_gb: Some(200),
    };
    assert_eq!(
        tracker.evaluate(perf, healthy, 1, Duration::from_secs(0)).0,
        VetoOutcome::Admit
    );

    // High lane-local memory PSI defers while sibling is running.
    let high_psi = ResourceSample {
        lane_psi_some_avg10_hundredths: Some(2500),
        ..healthy
    };
    let (out0, log0) = tracker.evaluate(perf, high_psi, 1, Duration::from_secs(10));
    assert!(matches!(out0, VetoOutcome::Defer(_)));
    assert!(log0);
    // Repeated identical reason suppresses duplicate log spam.
    let (out1, log1) = tracker.evaluate(perf, high_psi, 1, Duration::from_secs(20));
    assert!(matches!(out1, VetoOutcome::Defer(_)));
    assert!(!log1);

    // Reaching 10 min while sibling is still running transitions to waiting-for-alone.
    let (out_to, _) = tracker.evaluate(perf, high_psi, 1, Duration::from_secs(610));
    assert!(matches!(out_to, VetoOutcome::Defer(msg) if msg.contains("alone")));

    // Even if pressure flickers down after 10 min, holds until sibling finishes, then admits alone.
    let (out_still_busy, _) = tracker.evaluate(perf, healthy, 1, Duration::from_secs(615));
    assert!(matches!(out_still_busy, VetoOutcome::Defer(_)));
    let (out_alone, _) = tracker.evaluate(perf, high_psi, 0, Duration::from_secs(620));
    assert!(matches!(out_alone, VetoOutcome::AdmitAfterTimeoutAlone(_)));

    // Low MemAvailable and low disk on / also defer when running_count > 0.
    let low_mem = ResourceSample {
        mem_available_gib: Some(37), // 30 anon + 8 headroom = 38
        ..healthy
    };
    assert!(matches!(
        tracker.evaluate(perf, low_mem, 1, Duration::from_secs(700)).0,
        VetoOutcome::Defer(m) if m.contains("MemAvailable")
    ));
    let exact_mem = ResourceSample {
        mem_available_gib: Some(38), // 30 anon + 8 headroom = 38
        ..healthy
    };
    assert_eq!(
        tracker
            .evaluate(perf, exact_mem, 1, Duration::from_secs(705))
            .0,
        VetoOutcome::Admit
    );
    // Soft RAM veto proceeds with warning when alone (running_count == 0).
    assert!(matches!(
        tracker.evaluate(perf, low_mem, 0, Duration::from_secs(700)).0,
        VetoOutcome::AdmitAloneWithWarning(m) if m.contains("MemAvailable")
    ));
    let low_disk = ResourceSample {
        free_root_disk_gb: Some(70), // 65 floor + 6 growth = 71
        ..healthy
    };
    assert!(matches!(
        tracker.evaluate(perf, low_disk, 1, Duration::from_secs(700)).0,
        VetoOutcome::Defer(m) if m.contains("free disk on /")
    ));
    // Hard disk-floor violation fails closed even when alone (`running_count == 0`, #4492).
    assert!(matches!(
        tracker
            .evaluate(perf, low_disk, 0, Duration::from_secs(700))
            .0,
        VetoOutcome::FailClosed(m) if m.contains("free disk on /")
    ));
}

#[test]
fn hard_disk_floor_veto_fails_closed_alone_after_timeout_and_under_ram_pressure() {
    let plan = build_t3_plan(&base_input(32, ScheduleMode::Lanes)).unwrap();
    let perf = plan.nodes.iter().find(|n| n.name == "perf").unwrap();
    let policy = VetoPolicy {
        mem_headroom_gib: 8,
        psi_memory_max_hundredths: 2000,
        min_free_disk_gb: 65,
        max_wait: Duration::from_secs(600),
    };
    let mut tracker = VetoTracker::new(policy);
    let healthy = ResourceSample {
        mem_available_gib: Some(64),
        lane_psi_some_avg10_hundredths: Some(0),
        free_root_disk_gb: Some(200),
        free_target_disk_gb: Some(200),
    };

    // Target filesystem below floor + growth also fails closed when alone.
    let low_target_disk = ResourceSample {
        free_target_disk_gb: Some(70),
        ..healthy
    };
    assert!(matches!(
        tracker
            .evaluate(perf, low_target_disk, 0, Duration::from_secs(1))
            .0,
        VetoOutcome::FailClosed(m) if m.contains("free disk on target fs")
    ));

    // Simultaneous soft RAM pressure must NEVER mask a hard disk-floor violation.
    let low_mem_and_disk = ResourceSample {
        mem_available_gib: Some(10),
        free_root_disk_gb: Some(50),
        ..healthy
    };
    assert!(matches!(
        tracker
            .evaluate(perf, low_mem_and_disk, 0, Duration::from_secs(2))
            .0,
        VetoOutcome::FailClosed(m) if m.contains("free disk on /")
    ));

    // Waiting out `max_wait` while a sibling ran still fails closed once alone if disk stays low.
    assert!(matches!(
        tracker
            .evaluate(perf, low_target_disk, 1, Duration::from_secs(10))
            .0,
        VetoOutcome::Defer(_)
    ));
    assert!(matches!(
        tracker
            .evaluate(perf, low_target_disk, 1, Duration::from_secs(610))
            .0,
        VetoOutcome::Defer(m) if m.contains("alone")
    ));
    assert!(matches!(
        tracker
            .evaluate(perf, low_target_disk, 0, Duration::from_secs(620))
            .0,
        VetoOutcome::FailClosed(m) if m.contains("free disk on target fs")
    ));

    // Explicit `min_free_disk_gb == 0` opt-out disables the hard disk-floor veto.
    let mut disabled = VetoTracker::new(VetoPolicy {
        min_free_disk_gb: 0,
        ..policy
    });
    assert_eq!(
        disabled
            .evaluate(
                perf,
                ResourceSample {
                    free_root_disk_gb: Some(1),
                    free_target_disk_gb: Some(1),
                    ..healthy
                },
                0,
                Duration::from_secs(1),
            )
            .0,
        VetoOutcome::Admit
    );
}

#[rstest]
#[case::lanes(ScheduleMode::Lanes)]
#[case::serial(ScheduleMode::Serial)]
fn execute_t3_plan_fails_closed_on_hard_disk_veto_without_spawning_phases(
    #[case] mode: ScheduleMode,
) {
    struct LowDiskProbe;
    impl ResourceProbe for LowDiskProbe {
        fn sample(&self, _lane: Lane) -> ResourceSample {
            ResourceSample {
                mem_available_gib: Some(120),
                lane_psi_some_avg10_hundredths: Some(0),
                free_root_disk_gb: Some(50),
                free_target_disk_gb: Some(200),
            }
        }

        fn elapsed(&self) -> Duration {
            Duration::ZERO
        }
    }

    let plan = build_t3_plan(&base_input(32, mode)).unwrap();
    let executor = Arc::new(T3ScheduledExecutor::new(
        plan.clone(),
        FakePhaseRunner::new(),
        LowDiskProbe,
        VetoPolicy::default(),
        None,
        false,
    ));
    let err = execute_t3_plan(&plan, Arc::clone(&executor))
        .expect_err("hard disk-floor violation must abort T3 plan fail-closed");
    assert_eq!(err.exit_code, 1);
    assert!(
        err.message.contains("hard disk-floor veto") && err.message.contains("free disk on /"),
        "unexpected fatal message: {}",
        err.message
    );
    assert!(
        executor.realized_order().is_empty(),
        "no phase should be recorded as started when blocked by hard disk-floor veto"
    );
    assert!(
        executor.runner.recorded.lock().unwrap().is_empty(),
        "no phase should execute when blocked by hard disk-floor veto"
    );
}

#[test]
fn hard_disk_veto_latch_stays_sticky_after_worker_execute_blocks_sibling_admission() {
    use super::super::dag::{AdmissionDecision, StepExecutor};

    // 80 GiB free on `/` with a 65 GiB floor:
    // - `heavy-stress` requires 65 + 22 = 87 GiB -> FailClosed when alone (`running_count == 0`).
    // - `counts-deep` requires 65 + 3 = 68 GiB -> would otherwise Admit in the same
    //   `SchedulerState::admit_ready_in_stage` tick if the worker's `execute(heavy-stress)`
    //   cleared the `hard_veto_failures` abort latch.
    struct BorderlineDiskProbe;
    impl ResourceProbe for BorderlineDiskProbe {
        fn sample(&self, _lane: Lane) -> ResourceSample {
            ResourceSample {
                mem_available_gib: Some(120),
                lane_psi_some_avg10_hundredths: Some(0),
                free_root_disk_gb: Some(80),
                free_target_disk_gb: Some(200),
            }
        }

        fn elapsed(&self) -> Duration {
            Duration::ZERO
        }
    }

    let plan = build_t3_plan(&base_input(32, ScheduleMode::Lanes)).unwrap();
    let heavy_stress = plan
        .dag_nodes
        .iter()
        .find(|n| n.name == "heavy-stress")
        .expect("heavy-stress node")
        .clone();
    let counts_deep = plan
        .dag_nodes
        .iter()
        .find(|n| n.name == "counts-deep")
        .expect("counts-deep node")
        .clone();
    let policy = VetoPolicy {
        min_free_disk_gb: 65,
        ..VetoPolicy::default()
    };
    let executor = T3ScheduledExecutor::new(
        plan,
        NoopPhaseRunner,
        BorderlineDiskProbe,
        policy,
        None,
        false,
    );

    // 1. Main thread checks candidate 0 (`heavy-stress`) at `running_count == 0`:
    //    records hard veto failure and returns Admit so the DAG spawns it to fail closed.
    assert_eq!(
        executor.check_admission(&heavy_stress, 0),
        AdmissionDecision::Admit
    );

    // 2. Main thread calls `prepare_request` for `heavy-stress`, which must skip
    //    recording a realized start.
    let mut heavy_req = empty_step_request(heavy_stress);
    executor.prepare_request(&mut heavy_req, &["heavy-stress", "counts-deep"], false);
    assert!(
        executor.realized_order().is_empty(),
        "hard-vetoed phase must not be recorded in realized_order"
    );

    // 3. Spawned worker runs `execute(heavy-stress)` before the main thread finishes
    //    iterating remaining candidates in `admit_ready_in_stage`.
    let err = executor
        .execute(&heavy_req)
        .expect_err("hard-vetoed phase must return FatalGateError from execute()");
    assert_eq!(err.exit_code, 1);
    assert!(
        err.message.contains("hard disk-floor veto") && err.message.contains("heavy-stress"),
        "unexpected fatal message: {}",
        err.message
    );

    // 4. Main thread checks sibling candidate 1 (`counts-deep`) at `running_count == 1`:
    //    the abort latch must remain sticky and defer instead of admitting a sibling.
    assert_eq!(
        executor.check_admission(&counts_deep, 1),
        AdmissionDecision::Defer,
        "sibling admission must stay deferred after worker execute() returns FatalGateError"
    );
}

#[test]
fn token_pool_enforces_all_extra_exclusive_tokens() {
    let mut pool = TokenPool::new(32, 128);
    let d_a = ResourceDemand {
        cpu_tokens: 8,
        memory_gib_tokens: 4,
        exclusive: Some(ExclusiveToken::TargetDebug),
    };
    let d_b = ResourceDemand {
        cpu_tokens: 8,
        memory_gib_tokens: 4,
        exclusive: Some(ExclusiveToken::TargetRelease),
    };
    assert!(pool.try_acquire_with_extras(
        d_a,
        &[ExclusiveToken::JunitShared, ExclusiveToken::GitCommon]
    ));
    // Conflicting extra token `GitCommon` must be rejected even though `TargetRelease != TargetDebug`.
    assert!(!pool.try_acquire_with_extras(d_b, &[ExclusiveToken::GitCommon]));
    // Disjoint extra token succeeds concurrently.
    assert!(pool.try_acquire_with_extras(d_b, &[ExclusiveToken::FuzzWorktree]));
    // CPU downgrade lowers used_cpu safely without disturbing sibling tokens.
    pool.release_cpu_tokens(6);
    assert_eq!(pool.used_cpu(), 10);
    pool.release_with_extras(
        d_a,
        &[ExclusiveToken::JunitShared, ExclusiveToken::GitCommon],
    );
    pool.release_with_extras(
        ResourceDemand {
            cpu_tokens: 2,
            ..d_b
        },
        &[ExclusiveToken::FuzzWorktree],
    );
    assert_eq!(pool.used_cpu(), 0);
}

#[test]
fn phase_boundary_expansion_and_fold_pinning() {
    let plan = build_t3_plan(&base_input(32, ScheduleMode::LanesFold)).unwrap();
    let lazyfs = plan
        .nodes
        .iter()
        .find(|n| n.name == "lazyfs-smoke")
        .unwrap();
    let cs = plan
        .nodes
        .iter()
        .find(|n| n.name == "constrained-shuffled")
        .unwrap();
    let fuzz_run = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();

    // While Lane M (`perf`) is active, Lane T stays on 0-23.
    let g1 = resolve_runtime_grant(
        &plan,
        lazyfs,
        &[
            "lazyfs-smoke",
            "perf",
            "constrained-shuffled",
            "fuzz-run",
            "junit-scan",
        ],
        None,
    );
    assert_eq!(g1.cpus.format_spec(), "0-23");
    assert!(!g1.expanded);

    // Once Lane M narrows its own scope to 30-31, next Lane T phase expands to 0-29.
    let narrowed = CpuSet::parse("30-31").unwrap();
    let g2 = resolve_runtime_grant(
        &plan,
        lazyfs,
        &[
            "lazyfs-smoke",
            "perf",
            "constrained-shuffled",
            "fuzz-run",
            "junit-scan",
        ],
        Some(&narrowed),
    );
    assert_eq!(g2.cpus.format_spec(), "0-29");
    assert!(g2.expanded);

    // Once Lane M core empties, Lane T expands to full 0-31.
    let g3 = resolve_runtime_grant(
        &plan,
        lazyfs,
        &[
            "lazyfs-smoke",
            "constrained-shuffled",
            "fuzz-run",
            "junit-scan",
        ],
        None,
    );
    assert_eq!(g3.cpus.format_spec(), "0-31");
    assert!(g3.expanded);

    // In lanes-fold, constrained-shuffled stays pinned to 0-7 while fuzz-run is pending.
    let g_cs = resolve_runtime_grant(
        &plan,
        cs,
        &["constrained-shuffled", "fuzz-run", "junit-scan"],
        None,
    );
    assert_eq!(g_cs.cpus.format_spec(), "0-7");
    assert!(g_cs.folded);
    assert_eq!(g_cs.constrained_cpus, Some(8));

    // If constrained-shuffled already finished before fuzz-run starts, fuzz-run expands to 0-31 unscaled.
    let g_fr_alone = resolve_runtime_grant(&plan, fuzz_run, &["fuzz-run", "junit-scan"], None);
    assert_eq!(g_fr_alone.cpus.format_spec(), "0-31");
    assert!(g_fr_alone.expanded);
    assert!(!g_fr_alone.folded);
    assert_eq!(g_fr_alone.fuzz_target_seconds, None);
}

struct StaticProbe;

impl ResourceProbe for StaticProbe {
    fn sample(&self, _lane: Lane) -> ResourceSample {
        ResourceSample {
            mem_available_gib: Some(120),
            lane_psi_some_avg10_hundredths: Some(0),
            free_root_disk_gb: Some(200),
            free_target_disk_gb: Some(200),
        }
    }

    fn elapsed(&self) -> Duration {
        Duration::ZERO
    }
}

struct FakePhaseRunner {
    active_tokens: Mutex<BTreeMap<ExclusiveToken, String>>,
    active_cpus: Mutex<BTreeMap<String, CpuSet>>,
    token_collision: AtomicBool,
    cpu_collision: AtomicBool,
    exclusive_host_violation: AtomicBool,
    concurrent_record_active: AtomicUsize,
    peak_record_concurrency: AtomicUsize,
    peak_running: AtomicUsize,
    running_now: AtomicUsize,
    fold_overlap_observed: AtomicBool,
    delays_ms: BTreeMap<String, u64>,
    fail_phases: BTreeMap<String, i32>,
    recorded: Mutex<Vec<String>>,
    captured_envs: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
    fold_barrier: Option<Arc<Barrier>>,
    trigger_perf_tail_narrow: Option<CpuSet>,
}

impl FakePhaseRunner {
    fn new() -> Self {
        Self {
            active_tokens: Mutex::new(BTreeMap::new()),
            active_cpus: Mutex::new(BTreeMap::new()),
            token_collision: AtomicBool::new(false),
            cpu_collision: AtomicBool::new(false),
            exclusive_host_violation: AtomicBool::new(false),
            concurrent_record_active: AtomicUsize::new(0),
            peak_record_concurrency: AtomicUsize::new(0),
            peak_running: AtomicUsize::new(0),
            running_now: AtomicUsize::new(0),
            fold_overlap_observed: AtomicBool::new(false),
            delays_ms: BTreeMap::new(),
            fail_phases: BTreeMap::new(),
            recorded: Mutex::new(Vec::new()),
            captured_envs: Mutex::new(BTreeMap::new()),
            fold_barrier: None,
            trigger_perf_tail_narrow: None,
        }
    }
}

impl PhaseRunner for FakePhaseRunner {
    fn run_phase(
        &self,
        request: &StepExecutionRequest,
        spec: &T3NodeSpec,
        grant: &ResolvedNodeGrant,
        on_perf_tail: &(dyn Fn(Option<CpuSet>) + Send + Sync),
    ) -> Result<PhaseExecOutput, FatalGateError> {
        let now = self.running_now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_running.fetch_max(now, Ordering::SeqCst);
        if spec.is_exclusive_host && now > 1 {
            self.exclusive_host_violation.store(true, Ordering::SeqCst);
        }
        {
            let mut toks = self.active_tokens.lock().unwrap();
            for &t in &spec.tokens {
                if toks.insert(t, spec.name.clone()).is_some() {
                    self.token_collision.store(true, Ordering::SeqCst);
                }
            }
        }
        {
            let mut cpus = self.active_cpus.lock().unwrap();
            for other in cpus.values() {
                if !other.is_disjoint(&grant.cpus) {
                    self.cpu_collision.store(true, Ordering::SeqCst);
                }
            }
            cpus.insert(spec.name.clone(), grant.cpus.clone());
            if cpus.contains_key("constrained-shuffled") && cpus.contains_key("fuzz-run") {
                self.fold_overlap_observed.store(true, Ordering::SeqCst);
            }
        }
        {
            let env_map: BTreeMap<String, String> =
                request.node.env_overrides.iter().cloned().collect();
            self.captured_envs
                .lock()
                .unwrap()
                .insert(spec.name.clone(), env_map);
        }

        if spec.name == "perf"
            && let Some(ref narrow) = self.trigger_perf_tail_narrow
        {
            // Fire twice to prove single-shot callback semantics.
            on_perf_tail(Some(narrow.clone()));
            on_perf_tail(Some(narrow.clone()));
        }

        if let Some(ref barrier) = self.fold_barrier
            && (spec.name == "constrained-shuffled" || spec.name == "fuzz-run")
        {
            barrier.wait();
        }
        if let Some(&ms) = self.delays_ms.get(&spec.name)
            && ms > 0
        {
            std::thread::sleep(Duration::from_millis(ms));
        }

        {
            let mut cpus = self.active_cpus.lock().unwrap();
            cpus.remove(&spec.name);
        }
        {
            let mut toks = self.active_tokens.lock().unwrap();
            for &t in &spec.tokens {
                toks.remove(&t);
            }
        }
        self.running_now.fetch_sub(1, Ordering::SeqCst);

        let code = self.fail_phases.get(&spec.name).copied().unwrap_or(0);
        Ok(PhaseExecOutput {
            result: RawExecutionResult {
                raw_exit_status: code,
                effective_status: code,
                record_status: if code == 0 {
                    RecordStatus::Pass
                } else {
                    RecordStatus::Fail
                },
                elapsed_secs: 0,
                failure_class: if code == 0 {
                    FailureClass::None
                } else {
                    FailureClass::StepFailed
                },
                log_path: None,
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted: false,
            },
            lane_psi_some_avg10_hundredths: None,
        })
    }

    fn record_phase(
        &self,
        _node: &DagNode,
        spec: &T3NodeSpec,
        _grant: &ResolvedNodeGrant,
        _result: &RawExecutionResult,
    ) -> Result<(), FatalGateError> {
        let cur = self.concurrent_record_active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_record_concurrency
            .fetch_max(cur, Ordering::SeqCst);
        self.recorded.lock().unwrap().push(spec.name.clone());
        self.concurrent_record_active.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

#[rstest]
#[case::seed_1(1, ScheduleMode::Lanes, 32)]
#[case::seed_2(2, ScheduleMode::LanesFold, 32)]
#[case::seed_3(3, ScheduleMode::LanesFold, 16)]
#[case::seed_4(4, ScheduleMode::LanesFold, 64)]
#[case::seed_5(5, ScheduleMode::Lanes, 12)]
#[case::seed_6(6, ScheduleMode::Serial, 32)]
fn property_no_overlapping_tokens_or_cpus_and_serialized_record(
    #[case] seed: u64,
    #[case] schedule: ScheduleMode,
    #[case] cpus: usize,
) {
    let plan = build_t3_plan(&base_input(cpus, schedule)).unwrap();
    let mut runner = FakePhaseRunner::new();
    // Deterministic LCG jitter (0..6ms) across phases to explore distinct interleavings.
    let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    for node in &plan.nodes {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        runner
            .delays_ms
            .insert(node.name.clone(), (state >> 32) % 6);
    }
    let expected_count = plan.nodes.len();
    let exec = Arc::new(T3ScheduledExecutor::new(
        plan.clone(),
        runner,
        StaticProbe,
        VetoPolicy::default(),
        None,
        false,
    ));
    let summary = execute_t3_plan(&plan, Arc::clone(&exec)).unwrap();
    assert_eq!(summary.red, Vec::new());
    assert!(!exec.runner.token_collision.load(Ordering::SeqCst));
    assert!(!exec.runner.cpu_collision.load(Ordering::SeqCst));
    assert!(!exec.runner.exclusive_host_violation.load(Ordering::SeqCst));
    assert_eq!(
        exec.runner.peak_record_concurrency.load(Ordering::SeqCst),
        1
    );
    let recorded: BTreeSet<String> = exec
        .runner
        .recorded
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect();
    assert_eq!(recorded.len(), expected_count);
    assert_eq!(exec.realized_order().len(), expected_count);
}

#[test]
fn lanes_fold_overlaps_constrained_and_fuzz_run_and_keeps_going_on_failure() {
    let plan = build_t3_plan(&base_input(32, ScheduleMode::LanesFold)).unwrap();
    let mut runner = FakePhaseRunner::new();
    // Barrier guarantees constrained-shuffled and fuzz-run truly execute concurrently!
    runner.fold_barrier = Some(Arc::new(Barrier::new(2)));
    runner.fail_phases.insert("nextest-t3".to_owned(), 7);
    let exec = Arc::new(T3ScheduledExecutor::new(
        plan.clone(),
        runner,
        StaticProbe,
        VetoPolicy::default(),
        None,
        false,
    ));
    let summary = execute_t3_plan(&plan, Arc::clone(&exec)).unwrap();
    assert!(exec.runner.fold_overlap_observed.load(Ordering::SeqCst));
    assert!(!exec.runner.token_collision.load(Ordering::SeqCst));
    assert!(!exec.runner.cpu_collision.load(Ordering::SeqCst));
    assert_eq!(summary.first_red_status, Some(7));
    // fail-fast stays off: journeys, conformance, junit-scan all ran.
    let envs = exec.runner.captured_envs.lock().unwrap();
    assert!(envs.contains_key("journeys"));
    assert!(envs.contains_key("conformance"));
    assert_eq!(
        envs["junit-scan"]
            .get("GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        envs["fuzz-run"]
            .get("GOODFETCH_FUZZ_TARGET_SECONDS")
            .map(String::as_str),
        Some("2400")
    );
    assert_eq!(
        envs["fuzz-run"]
            .get("GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        envs["constrained-shuffled"]
            .get("GOODFETCH_GATE_RUNTIME_CONSTRAINED_CPUS")
            .map(String::as_str),
        Some("8")
    );
    assert_eq!(
        envs["constrained-shuffled"]
            .get("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS")
            .map(String::as_str),
        Some("0-7")
    );
}

#[test]
fn demand_downgrade_callback_fires_once_and_narrows_safely() {
    let plan = build_t3_plan(&base_input(32, ScheduleMode::Lanes)).unwrap();
    let mut runner = FakePhaseRunner::new();
    runner.trigger_perf_tail_narrow = Some(CpuSet::parse("30-31").unwrap());
    let events = Arc::new(Mutex::new(Vec::<DemandDowngradeEvent>::new()));
    let events_c = Arc::clone(&events);
    let cb = Arc::new(move |ev: &DemandDowngradeEvent| {
        events_c.lock().unwrap().push(ev.clone());
    });
    let exec = Arc::new(T3ScheduledExecutor::new(
        plan.clone(),
        runner,
        StaticProbe,
        VetoPolicy::default(),
        Some(cb),
        false,
    ));
    let summary = execute_t3_plan(&plan, Arc::clone(&exec)).unwrap();
    assert_eq!(summary.red, Vec::new());
    assert!(!exec.runner.cpu_collision.load(Ordering::SeqCst));
    let seen = events.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].phase, "perf");
    assert_eq!(seen[0].to_cores, 2);
}

#[test]
fn snapshot_phase_junit_files_moves_expected_reports_and_removes_originals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let target_root = root.join("target");
    let junit_dir = target_root.join("t3-junit");
    let t3_xml = target_root.join("nextest/t3/junit.xml");
    std::fs::create_dir_all(t3_xml.parent().unwrap()).unwrap();
    std::fs::write(&t3_xml, "<testsuite name='t3'/>").unwrap();
    let vitest_xml = target_root.join("junit/vitest/report.xml");
    std::fs::create_dir_all(vitest_xml.parent().unwrap()).unwrap();
    std::fs::write(&vitest_xml, "<testsuite name='vitest'/>").unwrap();

    super::exec::snapshot_phase_junit_files("nextest-t3", root, &target_root, &junit_dir).unwrap();
    assert!(!t3_xml.exists());
    assert!(junit_dir.join("nextest-t3/nextest-t3.xml").is_file());
    // Untouched sibling JUnit directory belongs to ts-python.
    assert!(vitest_xml.is_file());

    super::exec::snapshot_phase_junit_files("ts-python", root, &target_root, &junit_dir).unwrap();
    assert!(!vitest_xml.exists());
    assert!(junit_dir.join("ts-python/vitest/report.xml").is_file());
}

#[test]
fn snapshot_phase_junit_files_fails_closed_when_destination_cannot_be_created() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let target_root = root.join("target");
    let blocked_junit_dir = target_root.join("t3-junit");
    // Blocking file where a directory is expected forces create_dir_all/move failure.
    std::fs::create_dir_all(&target_root).unwrap();
    std::fs::write(&blocked_junit_dir, "not-a-directory").unwrap();

    let t3_xml = target_root.join("nextest/t3/junit.xml");
    std::fs::create_dir_all(t3_xml.parent().unwrap()).unwrap();
    std::fs::write(&t3_xml, "<testsuite name='t3'/>").unwrap();
    let err = super::exec::snapshot_phase_junit_files(
        "nextest-t3",
        root,
        &target_root,
        &blocked_junit_dir,
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("creating T3 phase JUnit directory"),
        "expected fail-closed directory creation error, got: {err:#}"
    );

    let vitest_xml = target_root.join("junit/vitest/report.xml");
    std::fs::create_dir_all(vitest_xml.parent().unwrap()).unwrap();
    std::fs::write(&vitest_xml, "<testsuite name='vitest'/>").unwrap();
    let dir_err = super::exec::snapshot_phase_junit_files(
        "ts-python",
        root,
        &target_root,
        &blocked_junit_dir,
    )
    .unwrap_err();
    assert!(
        format!("{dir_err:#}").contains("creating T3 phase JUnit directory"),
        "expected fail-closed move_dir_junits error, got: {dir_err:#}"
    );
}

#[test]
fn phase_boundary_expansion_preserves_explicit_timeout_overrides() {
    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.global_timeout_override_s = Some(777);
    let lane_m_perf_scaled = scale_lane_m_timeout_seconds(6000, 8);
    input
        .per_phase_timeout_overrides_s
        .insert("perf".to_owned(), lane_m_perf_scaled);
    input
        .per_phase_timeout_overrides_s
        .insert("fuzz-run".to_owned(), 1234);

    let plan = build_t3_plan(&input).unwrap();
    let lane_t_node = plan.nodes.iter().find(|n| n.name == "nextest-t3").unwrap();
    let perf_node = plan.nodes.iter().find(|n| n.name == "perf").unwrap();
    let fuzz_node = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();

    assert!(lane_t_node.has_timeout_override);
    assert!(perf_node.has_timeout_override);
    assert!(fuzz_node.has_timeout_override);

    // 1) Lane T expands when Lane M core phases are done.
    let expanded_t = resolve_runtime_grant(&plan, lane_t_node, &["nextest-t3"], None);
    assert!(expanded_t.expanded);
    assert_eq!(expanded_t.timeout_s, 777);

    // 2) Lane M expands when Lane T is done, even when explicit override equals scaled timeout.
    let expanded_m = resolve_runtime_grant(&plan, perf_node, &["perf"], None);
    assert!(expanded_m.expanded);
    assert_eq!(expanded_m.timeout_s, lane_m_perf_scaled);

    // 3) Folded `fuzz-run` expands un-folded when `constrained-shuffled` already completed.
    let expanded_fuzz = resolve_runtime_grant(&plan, fuzz_node, &["fuzz-run"], None);
    assert!(expanded_fuzz.expanded);
    assert!(!expanded_fuzz.folded);
    assert_eq!(expanded_fuzz.timeout_s, 1234);
}

#[test]
fn fuzz_build_holds_git_common_and_fuzz_worktree_tokens() {
    let plan = build_t3_plan(&base_input(32, ScheduleMode::LanesFold)).unwrap();
    let build = plan.nodes.iter().find(|n| n.name == "fuzz-build").unwrap();
    assert!(build.tokens.contains(&ExclusiveToken::FuzzWorktree));
    assert!(build.tokens.contains(&ExclusiveToken::GitCommon));
}

#[test]
fn non_linux_fallback_reports_cgroup_unavailability_before_zero_mem_available() {
    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.cgroup_cpuset_available = false;
    input.cgroup_unavailable_reason = Some("cgroup v2 cpuset delegation is Linux-only".to_owned());
    input.mem_available_gib = 0;

    let plan = build_t3_plan(&input).unwrap();
    assert_eq!(plan.effective_schedule, ScheduleMode::Serial);
    assert!(
        plan.fallback_notes[0].contains("cgroup v2 cpuset delegation is Linux-only"),
        "expected Linux-only cpuset note, got: {:?}",
        plan.fallback_notes
    );
}

#[test]
fn constrained_target_cpus_clamped_to_resolved_grant_cores() {
    let mut input = base_input(12, ScheduleMode::Lanes);
    input.lane_m_override = Some(LaneMOverride::Count(8));
    let plan = build_t3_plan(&input).unwrap();
    let constrained = plan
        .nodes
        .iter()
        .find(|n| n.name == "constrained-shuffled")
        .unwrap();
    let grant = resolve_runtime_grant(&plan, constrained, &["constrained-shuffled", "perf"], None);
    assert_eq!(grant.cores, 4);
    assert_eq!(grant.constrained_cpus, Some(4));
}

#[test]
fn ensure_valid_commit_label_handles_multibyte_utf8_safely() {
    assert_eq!(
        super::ensure_valid_commit_label("abcdef1234567890"),
        "abcdef1234"
    );
    assert_eq!(
        super::ensure_valid_commit_label("éééééééééééé"),
        "éééééééééé"
    );
    assert_eq!(super::ensure_valid_commit_label("short"), "short");
}

#[test]
fn parse_user_scope_unit_extracts_only_user_manager_scopes() {
    use super::exec::parse_user_scope_unit_from_proc_cgroup;

    assert_eq!(
        parse_user_scope_unit_from_proc_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/goodfetch-gate.slice/goodfetch-gate-42.scope\n"
        ),
        Some("goodfetch-gate-42.scope".to_owned())
    );
    assert_eq!(
        parse_user_scope_unit_from_proc_cgroup(
            "0::/user.slice/user-1000.slice/session-1108.scope\n"
        ),
        None
    );
    assert_eq!(
        parse_user_scope_unit_from_proc_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/worker.service\n"
        ),
        None
    );
    assert_eq!(parse_user_scope_unit_from_proc_cgroup("0::/\n"), None);
}

#[test]
fn swarm_dst_proptest_snapshot_sweeps_simulation_seed_junits_and_writes_phase_env() {
    use super::exec::{snapshot_phase_junit_files, write_phase_env_json};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let target_root = dir.path().join("target");
    let junit_dir = dir.path().join("t3-junit");
    let seed_dir = target_root.join("nextest/simulation-seed-42");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::write(
        seed_dir.join("junit.xml"),
        "<testsuites><testsuite name=\"sim\"/></testsuites>\n",
    )
    .unwrap();

    snapshot_phase_junit_files("swarm-dst-proptest", &root, &target_root, &junit_dir).unwrap();
    assert!(
        junit_dir
            .join("swarm-dst-proptest/nextest-simulation-seed-42.xml")
            .is_file(),
        "simulation-seed-42 junit must be swept into t3-junit/swarm-dst-proptest"
    );
    assert!(!seed_dir.join("junit.xml").exists());

    // Pre-existing order_seed written by the phase is preserved when exec writes cgroup limits.
    let phase_dir = junit_dir.join("constrained-shuffled");
    std::fs::create_dir_all(&phase_dir).unwrap();
    std::fs::write(phase_dir.join("phase-env.json"), r#"{"order_seed": 999}"#).unwrap();
    write_phase_env_json(&phase_dir, "0-7", "24G", true, None, Some(true));
    let parsed: crate::phase_env::PhaseEnv =
        serde_json::from_str(&std::fs::read_to_string(phase_dir.join("phase-env.json")).unwrap())
            .unwrap();
    assert_eq!(parsed.allowed_cpus.as_deref(), Some("0-7"));
    assert_eq!(parsed.memory_high.as_deref(), Some("24G"));
    assert_eq!(parsed.cpu_quota, None);
    assert_eq!(
        parsed.cgroup_enforcement,
        Some(crate::phase_env::CgroupEnforcement::SystemdRunScope)
    );
    assert_eq!(parsed.order_seed, Some(999));
    assert_eq!(parsed.detect_async_leaks, Some(true));

    // When `constrained-shuffled` records confirmed inner `systemctl-set-property`
    // enforcement, `write_phase_env_json` preserves those limits instead of overwriting
    // with lane defaults.
    std::fs::write(
        phase_dir.join("phase-env.json"),
        r#"{"allowed_cpus": "0-7", "memory_high": "32G", "cpu_quota": "800%", "cgroup_enforcement": "systemctl-set-property", "order_seed": 777, "detect_async_leaks": true}"#,
    )
    .unwrap();
    write_phase_env_json(&phase_dir, "0-23", "100G", true, None, None);
    let constrained: crate::phase_env::PhaseEnv =
        serde_json::from_str(&std::fs::read_to_string(phase_dir.join("phase-env.json")).unwrap())
            .unwrap();
    assert_eq!(constrained.allowed_cpus.as_deref(), Some("0-7"));
    assert_eq!(constrained.memory_high.as_deref(), Some("32G"));
    assert_eq!(constrained.cpu_quota.as_deref(), Some("800%"));
    assert_eq!(
        constrained.cgroup_enforcement,
        Some(crate::phase_env::CgroupEnforcement::SystemctlSetProperty)
    );
    assert_eq!(constrained.order_seed, Some(777));
    assert_eq!(constrained.detect_async_leaks, Some(true));
}

#[test]
fn write_phase_env_json_honors_cgroup_enforcement_and_never_trusts_unenforced_limits() {
    use super::exec::write_phase_env_json;
    use crate::phase_env::{CgroupEnforcement, PhaseEnv};

    let dir = tempfile::tempdir().unwrap();
    let phase_dir = dir.path().join("constrained-shuffled");
    std::fs::create_dir_all(&phase_dir).unwrap();

    // Confirmed `systemd-run-scope` inner limits are preserved cleanly.
    std::fs::write(
        phase_dir.join("phase-env.json"),
        r#"{"allowed_cpus": "0-7", "memory_high": "32G", "cpu_quota": "800%", "cgroup_enforcement": "systemd-run-scope", "order_seed": 777, "detect_async_leaks": true}"#,
    )
    .unwrap();
    write_phase_env_json(&phase_dir, "0-23", "100G", true, None, None);
    let enforced: PhaseEnv =
        serde_json::from_str(&std::fs::read_to_string(phase_dir.join("phase-env.json")).unwrap())
            .unwrap();
    assert_eq!(enforced.allowed_cpus.as_deref(), Some("0-7"));
    assert_eq!(enforced.memory_high.as_deref(), Some("32G"));
    assert_eq!(enforced.cpu_quota.as_deref(), Some("800%"));
    assert_eq!(
        enforced.cgroup_enforcement,
        Some(CgroupEnforcement::SystemdRunScope)
    );

    // X-16: When `constrained-shuffled` reports `unenforced`, `write_phase_env_json`
    // must NOT record `cpu_quota`, `memory_high`, or `allowed_cpus`.
    std::fs::write(
        phase_dir.join("phase-env.json"),
        r#"{"cgroup_enforcement": "unenforced", "order_seed": 888, "detect_async_leaks": true}"#,
    )
    .unwrap();
    write_phase_env_json(&phase_dir, "0-7", "24G", true, None, None);
    let unenforced: PhaseEnv =
        serde_json::from_str(&std::fs::read_to_string(phase_dir.join("phase-env.json")).unwrap())
            .unwrap();
    assert_eq!(unenforced.allowed_cpus, None);
    assert_eq!(unenforced.memory_high, None);
    assert_eq!(unenforced.cpu_quota, None);
    assert_eq!(
        unenforced.cgroup_enforcement,
        Some(CgroupEnforcement::Unenforced)
    );
    assert_eq!(unenforced.order_seed, Some(888));
    assert_eq!(unenforced.detect_async_leaks, Some(true));

    // X-16: Intended `cpu_quota` without an enforced `cgroup_enforcement` status is never
    // trusted as an enforced limit, and `scope_enforced = false` records `unenforced`.
    std::fs::write(
        phase_dir.join("phase-env.json"),
        r#"{"allowed_cpus": "0-7", "memory_high": "32G", "cpu_quota": "800%", "order_seed": 555, "detect_async_leaks": true}"#,
    )
    .unwrap();
    write_phase_env_json(&phase_dir, "0-23", "100G", false, None, None);
    let unverified: PhaseEnv =
        serde_json::from_str(&std::fs::read_to_string(phase_dir.join("phase-env.json")).unwrap())
            .unwrap();
    assert_eq!(unverified.allowed_cpus, None);
    assert_eq!(unverified.memory_high, None);
    assert_eq!(unverified.cpu_quota, None);
    assert_eq!(
        unverified.cgroup_enforcement,
        Some(CgroupEnforcement::Unenforced)
    );
    assert_eq!(unverified.order_seed, Some(555));
    assert_eq!(unverified.detect_async_leaks, Some(true));
}

#[test]
fn fold_perf_grants_24c_disjoint_alongside_constrained_shuffled_and_preserves_lanes() {
    let fold_plan = build_t3_plan(&base_input(32, ScheduleMode::LanesFold)).unwrap();
    let perf_spec = fold_plan.nodes.iter().find(|n| n.name == "perf").unwrap();
    let constrained_spec = fold_plan
        .nodes
        .iter()
        .find(|n| n.name == "constrained-shuffled")
        .unwrap();
    assert_eq!(perf_spec.anon_reservation_gib, 30);

    let rendered = render_plan(&fold_plan);
    assert!(rendered.contains("fold_perf_cpus=8-31"), "{rendered}");
    assert!(rendered.contains("fold_perf_cores=24"), "{rendered}");

    // When constrained-shuffled is the only remaining Lane-T node, perf gets 8-31 (24c)
    // and constrained-shuffled gets 0-7 (8c) with zero overlap.
    let remaining_fold = ["constrained-shuffled", "perf", "fuzz-build", "fuzz-run"];
    let perf_grant = resolve_runtime_grant(&fold_plan, perf_spec, &remaining_fold, None);
    let constrained_grant =
        resolve_runtime_grant(&fold_plan, constrained_spec, &remaining_fold, None);
    assert_eq!(constrained_grant.cpus.format_spec(), "0-7");
    assert_eq!(constrained_grant.cores, 8);
    assert_eq!(perf_grant.cpus.format_spec(), "8-31");
    assert_eq!(perf_grant.cores, 24);
    assert!(perf_grant.expanded);
    assert!(perf_grant.folded);
    assert!(constrained_grant.cpus.is_disjoint(&perf_grant.cpus));
    assert_eq!(
        perf_grant.timeout_s,
        scale_lane_m_timeout_seconds(perf_spec.base_timeout_s, 24)
    );

    // Same-tick readiness with only constrained-shuffled and perf also remains disjoint.
    let same_tick = ["constrained-shuffled", "perf"];
    let perf_same = resolve_runtime_grant(&fold_plan, perf_spec, &same_tick, None);
    let constrained_same = resolve_runtime_grant(&fold_plan, constrained_spec, &same_tick, None);
    assert_eq!(constrained_same.cpus.format_spec(), "0-7");
    assert_eq!(perf_same.cpus.format_spec(), "8-31");
    assert!(constrained_same.cpus.is_disjoint(&perf_same.cpus));

    // While another Lane-T node (heavy-stress) is still remaining, perf stays on lane_m (8c).
    let with_heavy = [
        "heavy-stress",
        "constrained-shuffled",
        "perf",
        "fuzz-build",
        "fuzz-run",
    ];
    let perf_unfolded = resolve_runtime_grant(&fold_plan, perf_spec, &with_heavy, None);
    assert_eq!(perf_unfolded.cpus.format_spec(), "24-31");
    assert_eq!(perf_unfolded.cores, 8);
    assert!(!perf_unfolded.folded);

    // `--schedule lanes` fallback is preserved untouched (fold_active == false).
    let lanes_plan = build_t3_plan(&base_input(32, ScheduleMode::Lanes)).unwrap();
    let lanes_perf = lanes_plan.nodes.iter().find(|n| n.name == "perf").unwrap();
    let lanes_grant = resolve_runtime_grant(&lanes_plan, lanes_perf, &remaining_fold, None);
    assert_eq!(lanes_grant.cpus.format_spec(), "24-31");
    assert_eq!(lanes_grant.cores, 8);
    assert!(!lanes_grant.folded);
}

#[test]
fn fold_wait_predicate_and_timings_median_estimator() {
    assert!(!should_hold_fuzz_run_for_constrained(
        false,
        Some(Duration::from_secs(0)),
        Some(Duration::from_secs(500)),
        None,
        Duration::from_secs(100),
    ));
    assert!(!should_hold_fuzz_run_for_constrained(
        true,
        None,
        Some(Duration::from_secs(500)),
        None,
        Duration::from_secs(100),
    ));
    assert!(!should_hold_fuzz_run_for_constrained(
        true,
        Some(Duration::from_secs(0)),
        None,
        None,
        Duration::from_secs(100),
    ));
    // 1000s expected, 399s elapsed -> 601s remaining -> do NOT hold (fold immediately).
    assert!(!should_hold_fuzz_run_for_constrained(
        true,
        Some(Duration::from_secs(10)),
        Some(Duration::from_secs(1000)),
        None,
        Duration::from_secs(409),
    ));
    // 1000s expected, 400s elapsed -> 600s remaining -> HOLD.
    assert!(should_hold_fuzz_run_for_constrained(
        true,
        Some(Duration::from_secs(10)),
        Some(Duration::from_secs(1000)),
        None,
        Duration::from_secs(410),
    ));
    // Overrun beyond expected median: hold while total fold-wait < 600s, release at >= 600s.
    assert!(should_hold_fuzz_run_for_constrained(
        true,
        Some(Duration::from_secs(0)),
        Some(Duration::from_secs(300)),
        Some(Duration::from_secs(100)),
        Duration::from_secs(699),
    ));
    assert!(!should_hold_fuzz_run_for_constrained(
        true,
        Some(Duration::from_secs(0)),
        Some(Duration::from_secs(300)),
        Some(Duration::from_secs(100)),
        Duration::from_secs(700),
    ));

    let jsonl = [
        r#"{"phase":"constrained-shuffled","duration_s":9999,"exit_code":0,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":100,"exit_code":1,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":5,"exit_code":0,"reused":true,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":0,"exit_code":0,"reused":false,"skipped":true}"#,
        r#"{"phase":"perf","duration_s":42,"exit_code":0,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":620,"exit_code":0,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":580,"exit_code":0,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":600,"exit_code":0,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":700,"exit_code":0,"reused":false,"skipped":false}"#,
        r#"{"phase":"constrained-shuffled","duration_s":590,"exit_code":0,"reused":false,"skipped":false}"#,
        "not-json-line",
    ]
    .join("\n");
    // Last 5 passing non-reused non-skipped rows: [580, 590, 600, 620, 700] -> median 600s
    assert_eq!(
        estimate_phase_duration_from_timings(&jsonl, "constrained-shuffled"),
        Some(Duration::from_secs(600))
    );
    assert_eq!(
        estimate_phase_duration_from_timings("", "constrained-shuffled"),
        None
    );
}

#[test]
fn fuzz_build_and_fuzz_run_share_unscaled_checkpoint_budget_across_fold_and_solo() {
    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.fuzz_mode = FuzzScope::Deep;
    let plan = build_t3_plan(&input).unwrap();
    let build = plan.nodes.iter().find(|n| n.name == "fuzz-build").unwrap();
    let run = plan.nodes.iter().find(|n| n.name == "fuzz-run").unwrap();

    let env_val = |env: &[(String, String)], key: &str| -> Option<String> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    };

    // fuzz-build (while Lane T active), folded fuzz-run (24c, 2400s wall-time),
    // and solo fuzz-run (32c, 1800s default wall-time) must all emit the exact
    // same checkpoint budget (1800s = 57,600 CPU-seconds on 32c).
    let build_grant = resolve_runtime_grant(
        &plan,
        build,
        &["constrained-shuffled", "fuzz-build", "fuzz-run"],
        None,
    );
    let mut build_env = Vec::new();
    populate_phase_env(&plan, build, &build_grant, false, &mut build_env);
    assert_eq!(
        env_val(
            &build_env,
            "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS"
        )
        .as_deref(),
        Some("1800")
    );
    assert_eq!(
        env_val(&build_env, "GOODFETCH_FUZZ_TARGET_SECONDS"),
        None,
        "fuzz-build must not inject folded 2400s wall-time into GOODFETCH_FUZZ_TARGET_SECONDS"
    );

    let folded_grant =
        resolve_runtime_grant(&plan, run, &["constrained-shuffled", "fuzz-run"], None);
    let mut folded_env = Vec::new();
    populate_phase_env(&plan, run, &folded_grant, false, &mut folded_env);
    assert_eq!(
        env_val(&folded_env, "GOODFETCH_FUZZ_TARGET_SECONDS").as_deref(),
        Some("2400")
    );
    assert_eq!(
        env_val(
            &folded_env,
            "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS"
        )
        .as_deref(),
        Some("1800")
    );

    let solo_grant = resolve_runtime_grant(&plan, run, &["fuzz-run"], None);
    let mut solo_env = Vec::new();
    populate_phase_env(&plan, run, &solo_grant, false, &mut solo_env);
    assert_eq!(env_val(&solo_env, "GOODFETCH_FUZZ_TARGET_SECONDS"), None);
    assert_eq!(
        env_val(
            &solo_env,
            "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS"
        )
        .as_deref(),
        Some("1800")
    );

    // Explicit caller override GOODFETCH_FUZZ_TARGET_SECONDS=3600 propagates as
    // checkpoint budget 3600 everywhere while folded fuzz-run scales wall-time to 4800.
    input.caller_fuzz_target_seconds = Some(3600);
    let override_plan = build_t3_plan(&input).unwrap();
    let o_build = override_plan
        .nodes
        .iter()
        .find(|n| n.name == "fuzz-build")
        .unwrap();
    let o_run = override_plan
        .nodes
        .iter()
        .find(|n| n.name == "fuzz-run")
        .unwrap();
    for (spec, rem, expected_target) in [
        (
            o_build,
            &["constrained-shuffled", "fuzz-build", "fuzz-run"][..],
            Some("3600"),
        ),
        (
            o_run,
            &["constrained-shuffled", "fuzz-run"][..],
            Some("4800"),
        ),
        (o_run, &["fuzz-run"][..], Some("3600")),
    ] {
        let g = resolve_runtime_grant(&override_plan, spec, rem, None);
        let mut e = Vec::new();
        populate_phase_env(&override_plan, spec, &g, false, &mut e);
        assert_eq!(
            env_val(&e, "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS").as_deref(),
            Some("3600")
        );
        assert_eq!(
            env_val(&e, "GOODFETCH_FUZZ_TARGET_SECONDS").as_deref(),
            expected_target
        );
    }
}

#[test]
fn fold_wait_holds_fuzz_run_until_constrained_finishes_then_runs_solo_32c() {
    struct HoldRunner {
        constrained_entered: Barrier,
        constrained_finished: AtomicBool,
        fuzz_saw_constrained_finished: AtomicBool,
    }
    impl PhaseRunner for HoldRunner {
        fn run_phase(
            &self,
            _request: &StepExecutionRequest,
            spec: &T3NodeSpec,
            _grant: &ResolvedNodeGrant,
            _on_perf_tail: &(dyn Fn(Option<CpuSet>) + Send + Sync),
        ) -> Result<PhaseExecOutput, FatalGateError> {
            if spec.name == "constrained-shuffled" {
                self.constrained_entered.wait();
                // Stay in-flight briefly so counts-deep -> perf -> fuzz-build finish
                // and fuzz-run becomes ready while constrained-shuffled is still running,
                // triggering fold-wait deferral in check_admission.
                std::thread::sleep(Duration::from_millis(150));
                self.constrained_finished.store(true, Ordering::Release);
            } else if spec.name == "counts-deep" {
                // `counts-deep` holds only TargetRelease (never GitCommon), so heavy-stress
                // completes and constrained-shuffled starts without any token deadlock.
                self.constrained_entered.wait();
            } else if spec.name == "fuzz-run" {
                self.fuzz_saw_constrained_finished.store(
                    self.constrained_finished.load(Ordering::Acquire),
                    Ordering::Release,
                );
            }
            Ok(PhaseExecOutput {
                result: RawExecutionResult {
                    raw_exit_status: 0,
                    effective_status: 0,
                    record_status: RecordStatus::Pass,
                    elapsed_secs: 0,
                    failure_class: FailureClass::None,
                    log_path: None,
                    junit_path: None,
                    halt_kind: HaltKind::None,
                    breaker_reason: None,
                    record_evidence: Vec::new(),
                    ran_test_step: true,
                    interrupted: false,
                },
                lane_psi_some_avg10_hundredths: None,
            })
        }

        fn record_phase(
            &self,
            _node: &DagNode,
            _spec: &T3NodeSpec,
            _grant: &ResolvedNodeGrant,
            _result: &RawExecutionResult,
        ) -> Result<(), FatalGateError> {
            Ok(())
        }
    }

    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.fuzz_mode = FuzzScope::Quick;
    let plan = build_t3_plan(&input).unwrap();

    let runner = HoldRunner {
        constrained_entered: Barrier::new(2),
        constrained_finished: AtomicBool::new(false),
        fuzz_saw_constrained_finished: AtomicBool::new(false),
    };
    let executor = Arc::new(
        T3ScheduledExecutor::new(
            plan.clone(),
            runner,
            StaticProbe,
            VetoPolicy::default(),
            None,
            false,
        )
        .with_expected_constrained_duration(Some(Duration::from_secs(300))),
    );
    let summary = execute_t3_plan(&plan, Arc::clone(&executor)).unwrap();
    assert_eq!(summary.red, Vec::new());
    assert!(
        executor
            .runner
            .fuzz_saw_constrained_finished
            .load(Ordering::Acquire),
        "fuzz-run must wait until constrained-shuffled finishes when remaining <= 600s"
    );

    let realized = executor.realized_order();
    let fuzz = realized
        .iter()
        .find(|entry| entry.phase == "fuzz-run")
        .expect("fuzz-run realized");
    assert_eq!(
        fuzz.cores, 32,
        "fuzz-run must launch solo on 32c after fold-wait"
    );
    assert!(fuzz.expanded && !fuzz.folded);
}

#[test]
fn solo_expanded_perf_skips_tail_narrowing_while_concurrent_perf_narrows() {
    use super::exec::should_narrow_perf_scope;

    let plan = build_t3_plan(&base_input(32, ScheduleMode::LanesFold)).unwrap();
    let perf = plan.nodes.iter().find(|n| n.name == "perf").unwrap();

    // Solo perf (no Lane-T sibling remaining): expanded=true, folded=false -> skip narrowing.
    let solo = resolve_runtime_grant(&plan, perf, &["perf", "fuzz-build", "fuzz-run"], None);
    assert!(solo.expanded && !solo.folded && solo.cores == 32);
    assert!(!should_narrow_perf_scope(&solo));

    // Folded perf alongside constrained-shuffled: expanded=true, folded=true -> skip narrowing
    // because no pending DAG node can claim cores 8..C-3 while constrained-shuffled holds 0-7,
    // and narrowing 24c -> 2c only throttles size-limit and in-target new-bench admit().
    let folded = resolve_runtime_grant(
        &plan,
        perf,
        &["constrained-shuffled", "perf", "fuzz-build", "fuzz-run"],
        None,
    );
    assert!(folded.expanded && folded.folded && folded.cores == 24);
    assert!(!should_narrow_perf_scope(&folded));

    // Normal 8c concurrent perf alongside Lane-T: expanded=false, folded=false -> still narrows.
    let lane_m = resolve_runtime_grant(
        &plan,
        perf,
        &[
            "nextest-t3",
            "constrained-shuffled",
            "perf",
            "fuzz-build",
            "fuzz-run",
        ],
        None,
    );
    assert!(!lane_m.expanded && !lane_m.folded && lane_m.cores == 8);
    assert!(should_narrow_perf_scope(&lane_m));
}

struct NoopPhaseRunner;

impl PhaseRunner for NoopPhaseRunner {
    fn run_phase(
        &self,
        _request: &StepExecutionRequest,
        _spec: &T3NodeSpec,
        _grant: &ResolvedNodeGrant,
        _on_perf_tail: &(dyn Fn(Option<CpuSet>) + Send + Sync),
    ) -> Result<PhaseExecOutput, FatalGateError> {
        Ok(PhaseExecOutput {
            result: RawExecutionResult {
                raw_exit_status: 0,
                effective_status: 0,
                record_status: RecordStatus::Pass,
                elapsed_secs: 0,
                failure_class: FailureClass::None,
                log_path: None,
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted: false,
            },
            lane_psi_some_avg10_hundredths: None,
        })
    }

    fn record_phase(
        &self,
        _node: &DagNode,
        _spec: &T3NodeSpec,
        _grant: &ResolvedNodeGrant,
        _result: &RawExecutionResult,
    ) -> Result<(), FatalGateError> {
        Ok(())
    }
}

fn empty_step_request(node: DagNode) -> StepExecutionRequest {
    StepExecutionRequest {
        node,
        action: super::super::dag::StepAction::Run,
        members: Vec::new(),
        all_plan_members: Vec::new(),
        plan_members_raw: None,
        previous: String::new(),
        planned_head: String::new(),
        perf_base: None,
        earned_file: None,
        scope: None,
    }
}

#[test]
fn prepare_request_sets_constrained_started_at_synchronously_for_same_tick_fold_wait() {
    use super::super::dag::{AdmissionDecision, StepExecutor};

    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.fuzz_mode = FuzzScope::Deep;
    let plan = build_t3_plan(&input).unwrap();
    let constrained_node = plan
        .dag_nodes
        .iter()
        .find(|n| n.name == "constrained-shuffled")
        .expect("constrained-shuffled node")
        .clone();
    let fuzz_run_node = plan
        .dag_nodes
        .iter()
        .find(|n| n.name == "fuzz-run")
        .expect("fuzz-run node")
        .clone();

    let executor = T3ScheduledExecutor::new(
        plan,
        NoopPhaseRunner,
        StaticProbe,
        VetoPolicy::default(),
        None,
        false,
    )
    .with_expected_constrained_duration(Some(Duration::from_secs(300)));

    let mut constrained_req = empty_step_request(constrained_node.clone());
    // Synchronously prepare constrained-shuffled without running execute() yet,
    // mirroring the exact same-tick admission loop in `dag::admit_ready_in_stage`.
    executor.prepare_request(
        &mut constrained_req,
        &["constrained-shuffled", "fuzz-run"],
        false,
    );
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 1),
        AdmissionDecision::Defer,
        "same-tick check_admission(fuzz-run) must observe constrained_started_at and defer"
    );

    // Even after the worker thread returns from execute(), constrained_started_at must stay
    // set until the scheduler thread processes completion in record() (prevents A-8 race
    // admitting fuzz-run folded while constrained-shuffled is still NodeState::Running).
    let exec_res = executor.execute(&constrained_req).unwrap();
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 1),
        AdmissionDecision::Defer,
        "post-execute pre-record check_admission(fuzz-run) must still defer"
    );

    // Once record() runs on the scheduler thread, constrained_started_at is cleared.
    executor.record(&constrained_node, &exec_res).unwrap();
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 0),
        AdmissionDecision::Admit,
        "after record(constrained-shuffled), fuzz-run must admit solo"
    );
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 1),
        AdmissionDecision::Admit,
        "after record(constrained-shuffled), constrained_started_at must be None"
    );
}

#[test]
fn fold_wait_releases_fuzz_run_after_600s_cap_when_constrained_overruns() {
    use super::super::dag::{AdmissionDecision, StepExecutor};
    use std::sync::atomic::AtomicU64;

    struct ClockProbe(AtomicU64);
    impl ResourceProbe for ClockProbe {
        fn sample(&self, _lane: Lane) -> ResourceSample {
            ResourceSample {
                mem_available_gib: Some(120),
                lane_psi_some_avg10_hundredths: Some(0),
                free_root_disk_gb: Some(200),
                free_target_disk_gb: Some(200),
            }
        }

        fn elapsed(&self) -> Duration {
            Duration::from_secs(self.0.load(Ordering::SeqCst))
        }
    }

    let mut input = base_input(32, ScheduleMode::LanesFold);
    input.fuzz_mode = FuzzScope::Deep;
    let plan = build_t3_plan(&input).unwrap();
    let constrained_node = plan
        .dag_nodes
        .iter()
        .find(|n| n.name == "constrained-shuffled")
        .unwrap()
        .clone();
    let fuzz_run_node = plan
        .dag_nodes
        .iter()
        .find(|n| n.name == "fuzz-run")
        .unwrap()
        .clone();

    let executor = T3ScheduledExecutor::new(
        plan,
        NoopPhaseRunner,
        ClockProbe(AtomicU64::new(0)),
        VetoPolicy::default(),
        None,
        false,
    )
    .with_expected_constrained_duration(Some(Duration::from_secs(300)));

    let mut constrained_req = empty_step_request(constrained_node);
    executor.prepare_request(
        &mut constrained_req,
        &["constrained-shuffled", "fuzz-run"],
        false,
    );

    // At t=100s, expected remaining = 200s <= 600s -> defers and arms first_fold_wait_at=100s.
    executor.probe.0.store(100, Ordering::SeqCst);
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 1),
        AdmissionDecision::Defer
    );

    // At t=699s (constrained-shuffled overran 300s median by 399s; waited 599s < 600s) -> still defers.
    executor.probe.0.store(699, Ordering::SeqCst);
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 1),
        AdmissionDecision::Defer
    );

    // At t=700s (waited 600s >= FUZZ_FOLD_WAIT_THRESHOLD_SECS) -> releases to fold!
    executor.probe.0.store(700, Ordering::SeqCst);
    assert_eq!(
        executor.check_admission(&fuzz_run_node, 1),
        AdmissionDecision::Admit,
        "must stop deferring fuzz-run once 600s fold-wait cap elapses"
    );
}

#[test]
fn base_fuzz_target_seconds_matches_fuzz_nightly_formula() {
    let n = FALLBACK_FUZZ_TARGET_COUNT;

    // Off & Replay always return None regardless of overrides.
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Off, 32, n, Some(900), Some(7200)),
        None
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Replay, 32, n, Some(900), Some(7200)),
        None
    );

    // Quick ignores GOODFETCH_FUZZ_SECONDS and defaults to 600s unless TARGET_SECONDS is set.
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Quick, 32, n, None, Some(7200)),
        Some(600)
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Quick, 16, n, Some(450), Some(7200)),
        Some(450)
    );

    // Deep matches `ci/fuzz-nightly.sh`: TARGET_SECONDS wins, else total / ceil(n / total_cpus).
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 32, n, None, None),
        Some(1800)
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 16, n, None, None),
        Some(1200)
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 48, n, None, None),
        Some(3600)
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 32, n, None, Some(7200)),
        Some(3600)
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 32, n, None, Some(20)),
        Some(10)
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 32, n, Some(900), Some(7200)),
        Some(900)
    );
    // share == 0 returns None so fuzz-nightly.sh fails loudly instead of clamping or clobbering.
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 32, n, None, Some(1)),
        None
    );
    assert_eq!(
        base_fuzz_target_seconds(FuzzScope::Deep, 16, n, None, Some(2)),
        None
    );
}

#[test]
fn discover_fuzz_target_count_tracks_workspace_manifests_and_adjusts_plan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "--quiet"]);
    // Non-git or empty repo falls back safely.
    assert_eq!(try_discover_fuzz_target_count(root), None);
    assert_eq!(discover_fuzz_target_count(root), FALLBACK_FUZZ_TARGET_COUNT);

    std::fs::create_dir_all(root.join("crates/alpha/fuzz")).unwrap();
    std::fs::create_dir_all(root.join("crates/ignored/fuzz")).unwrap();
    std::fs::write(
        root.join("crates/alpha/fuzz/Cargo.toml"),
        "[package]\nname = \"alpha-fuzz\"\n[package.metadata]\ncargo-fuzz = true\n[[bin]]\nname = \"t1\"\n[[bin]]\nname = \"t2\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/ignored/fuzz/Cargo.toml"),
        "[package]\nname = \"ignored-fuzz\"\n[[bin]]\nname = \"not_fuzz\"\n",
    )
    .unwrap();
    run_git(&[
        "add",
        "crates/alpha/fuzz/Cargo.toml",
        "crates/ignored/fuzz/Cargo.toml",
    ]);
    assert_eq!(try_discover_fuzz_target_count(root), Some(2));

    // Adding a synthetic target changes discovered count immediately.
    std::fs::write(
        root.join("crates/alpha/fuzz/Cargo.toml"),
        "[package]\nname = \"alpha-fuzz\"\n[package.metadata]\ncargo-fuzz = true\n[[bin]]\nname = \"t1\"\n[[bin]]\nname = \"t2\"\n[[bin]]\nname = \"t3\"\n",
    )
    .unwrap();
    assert_eq!(discover_fuzz_target_count(root), 3);

    // Verify dynamic target count alters scheduled rounds, single-round oversub, and target seconds.
    let mut small = base_input(32, ScheduleMode::LanesFold);
    small.fuzz_target_count = 32; // fits in 1 round on 32c (base=3600) and <= 36 on 24c fold
    let small_plan = build_t3_plan(&small).unwrap();
    let small_fuzz = small_plan
        .nodes
        .iter()
        .find(|n| n.name == "fuzz-run")
        .unwrap();
    assert!(small_fuzz.fuzz_allow_single_round);
    assert_eq!(small_fuzz.fuzz_target_seconds, Some(4800));

    let mut large = base_input(32, ScheduleMode::LanesFold);
    large.fuzz_target_count = 37; // exceeds 1.5x of 24c (36), so single-round disables
    let large_plan = build_t3_plan(&large).unwrap();
    let large_fuzz = large_plan
        .nodes
        .iter()
        .find(|n| n.name == "fuzz-run")
        .unwrap();
    assert!(!large_fuzz.fuzz_allow_single_round);
    assert_eq!(large_fuzz.fuzz_target_seconds, Some(1800));
}

#[cfg(unix)]
#[test]
fn discovered_fuzz_target_count_matches_fuzz_nightly_dry_run() {
    use std::os::unix::fs::PermissionsExt as _;

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let discovered = try_discover_fuzz_target_count(repo_root)
        .expect("workspace must have tracked cargo-fuzz manifests");
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let sudo = bin_dir.join("sudo");
    std::fs::write(
        &sudo,
        "#!/bin/sh\nwhile [ \"$1\" != -- ] && [ $# -gt 0 ]; do shift; done\n[ \"$1\" = -- ] && shift\nfor arg in \"$@\"; do case \"$arg\" in *hosts.yml|*git-credentials|*.env) exit 1 ;; esac; done\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned())
    );
    let out = std::process::Command::new("bash")
        .arg(repo_root.join("ci/fuzz-nightly.sh"))
        .arg("--dry-run")
        .current_dir(repo_root)
        .env("PATH", path_env)
        .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
        .env("GH_CONFIG_DIR", dir.path().join("gh"))
        .env_remove("GOODFETCH_FUZZ_MODE")
        .env_remove("GOODFETCH_FUZZ_STAGE")
        .env_remove("GOODFETCH_FUZZ_TARGET_SECONDS")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fuzz-nightly.sh --dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let dry_run_targets: usize = stdout
        .lines()
        .find_map(|line| line.strip_prefix("targets="))
        .expect("expected targets=<N> in dry-run output")
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        discovered, dry_run_targets,
        "t3_sched dynamic discovery must match ci/fuzz-nightly.sh --dry-run"
    );
}

struct FuzzPhaseEnvCheck<'a> {
    phase: &'a str,
    remaining: &'a [&'a str],
    expected_checkpoint: Option<&'a str>,
    expected_target: Option<&'a str>,
}

fn assert_fuzz_phase_envs(plan: &super::T3SchedulePlan, checks: &[FuzzPhaseEnvCheck<'_>]) {
    let env_val = |env: &[(String, String)], key: &str| -> Option<String> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    };
    for check in checks {
        let spec = plan.nodes.iter().find(|n| n.name == check.phase).unwrap();
        let grant = resolve_runtime_grant(plan, spec, check.remaining, None);
        let mut env = Vec::new();
        populate_phase_env(plan, spec, &grant, false, &mut env);
        assert_eq!(
            env_val(&env, "GOODFETCH_GATE_RUNTIME_T3_FUZZ_CHECKPOINT_SECONDS").as_deref(),
            check.expected_checkpoint,
            "checkpoint env mismatch for {} ({:?})",
            check.phase,
            check.remaining
        );
        assert_eq!(
            env_val(&env, "GOODFETCH_FUZZ_TARGET_SECONDS").as_deref(),
            check.expected_target,
            "target env mismatch for {} ({:?})",
            check.phase,
            check.remaining
        );
    }
}

fn fuzz_check<'a>(
    phase: &'a str,
    remaining: &'a [&'a str],
    expected_checkpoint: Option<&'a str>,
    expected_target: Option<&'a str>,
) -> FuzzPhaseEnvCheck<'a> {
    FuzzPhaseEnvCheck {
        phase,
        remaining,
        expected_checkpoint,
        expected_target,
    }
}

#[test]
fn caller_fuzz_seconds_and_16c_deep_align_checkpoints_and_omit_zero_share() {
    // 1. 32c with GOODFETCH_FUZZ_SECONDS=7200 -> base=3600 across fuzz-build, folded/solo fuzz-run, serial fuzz-32.
    let mut input_7200 = base_input(32, ScheduleMode::LanesFold);
    input_7200.caller_fuzz_seconds = Some(7200);
    let plan_7200 = build_t3_plan(&input_7200).unwrap();
    assert_fuzz_phase_envs(
        &plan_7200,
        &[
            fuzz_check(
                "fuzz-build",
                &["constrained-shuffled", "fuzz-build", "fuzz-run"],
                Some("3600"),
                None,
            ),
            fuzz_check(
                "fuzz-run",
                &["constrained-shuffled", "fuzz-run"],
                Some("3600"),
                Some("4800"),
            ),
            fuzz_check("fuzz-run", &["fuzz-run"], Some("3600"), None),
        ],
    );
    let mut serial_7200 = input_7200;
    serial_7200.requested_schedule = ScheduleMode::Serial;
    let splan_7200 = build_t3_plan(&serial_7200).unwrap();
    assert_fuzz_phase_envs(
        &splan_7200,
        &[fuzz_check("fuzz-32", &["fuzz-32"], Some("3600"), None)],
    );

    // 2. 16c disjoint-cores deep default -> base=1200 everywhere (fixes A-9).
    let mut input_16c = base_input(16, ScheduleMode::LanesFold);
    input_16c.mode = T3Mode::DisjointCores;
    let plan_16c = build_t3_plan(&input_16c).unwrap();
    assert_fuzz_phase_envs(
        &plan_16c,
        &[
            fuzz_check(
                "fuzz-build",
                &["constrained-shuffled", "fuzz-build", "fuzz-run"],
                Some("1200"),
                None,
            ),
            fuzz_check(
                "fuzz-run",
                &["constrained-shuffled", "fuzz-run"],
                Some("1200"),
                Some("1200"),
            ),
            fuzz_check("fuzz-run", &["fuzz-run"], Some("1200"), None),
        ],
    );

    // 3. share == 0 (GOODFETCH_FUZZ_SECONDS=1 on 32c) omits BOTH vars so fuzz-nightly.sh fails loudly.
    let mut input_zero = base_input(32, ScheduleMode::LanesFold);
    input_zero.caller_fuzz_seconds = Some(1);
    let plan_zero = build_t3_plan(&input_zero).unwrap();
    assert_fuzz_phase_envs(
        &plan_zero,
        &[fuzz_check(
            "fuzz-run",
            &["constrained-shuffled", "fuzz-run"],
            None,
            None,
        )],
    );
}

#[test]
fn small_ram_24gib_host_clamps_perf_30gib_token_demand_without_deadlock() {
    let mut input = base_input(32, ScheduleMode::Lanes);
    input.mem_available_gib = 24;
    let plan = build_t3_plan(&input).unwrap();
    assert_eq!(plan.effective_schedule, ScheduleMode::Lanes);
    let perf = plan.nodes.iter().find(|n| n.name == "perf").unwrap();
    assert_eq!(perf.anon_reservation_gib, 30);

    let executor = Arc::new(T3ScheduledExecutor::new(
        plan.clone(),
        FakePhaseRunner::new(),
        StaticProbe,
        VetoPolicy::default(),
        None,
        false,
    ));
    let summary = execute_t3_plan(&plan, Arc::clone(&executor)).unwrap();
    assert_eq!(summary.red, Vec::new());
    assert!(
        executor
            .realized_order()
            .iter()
            .any(|entry| entry.phase == "perf"),
        "perf must run without deadlocking when mem_available_gib (24) < anon_reservation_gib (30)"
    );
}

#[test]
fn render_phase_meta_kv_emits_serial_junit_timeouts_kill_after_and_fuzz_budget() {
    let kv = super::render_phase_meta_kv(&super::PhaseMetaQuery {
        mode: T3Mode::QuietWindow,
        fuzz_mode: FuzzScope::Deep,
        cpus: 32,
        fuzz_target_count: 33,
        caller_fuzz_target_seconds: None,
        caller_fuzz_seconds: None,
    });
    let map: BTreeMap<&str, &str> = kv.lines().filter_map(|line| line.split_once('=')).collect();
    assert_eq!(
        map.get("serial_phases").copied(),
        Some(
            "nextest-t3 ts-python journeys visual-docs docker-sinks lazyfs-smoke conformance counts-deep perf daemon-soak fuzz-32 swarm-dst-proptest heavy-stress constrained-shuffled junit-scan"
        )
    );
    assert_eq!(
        map.get("junit_phases").copied(),
        Some(
            "nextest-t3 ts-python visual-docs docker-sinks lazyfs-smoke counts-deep perf daemon-soak swarm-dst-proptest heavy-stress constrained-shuffled"
        )
    );
    assert_eq!(map.get("timeout.nextest-t3").copied(), Some("2400"));
    assert_eq!(map.get("timeout.junit-scan").copied(), Some("900"));
    assert_eq!(map.get("timeout.fuzz-32").copied(), Some("9000"));
    assert_eq!(map.get("timeout.fuzz-build").copied(), Some("1800"));
    assert_eq!(map.get("kill_after.fuzz-32").copied(), Some("360"));
    assert_eq!(map.get("kill_after.fuzz-run").copied(), Some("360"));
    assert_eq!(map.get("kill_after.nextest-t3").copied(), Some("30"));
    assert_eq!(map.get("fuzz_target_count").copied(), Some("33"));
    assert_eq!(map.get("fuzz_target_seconds").copied(), Some("1800"));

    let disjoint_kv = super::render_phase_meta_kv(&super::PhaseMetaQuery {
        mode: T3Mode::DisjointCores,
        fuzz_mode: FuzzScope::Deep,
        cpus: 16,
        fuzz_target_count: 33,
        caller_fuzz_target_seconds: None,
        caller_fuzz_seconds: Some(3600),
    });
    let disjoint: BTreeMap<&str, &str> = disjoint_kv
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    assert_eq!(
        disjoint.get("serial_phases").copied(),
        Some(
            "nextest-t3 ts-python journeys visual-docs docker-sinks lazyfs-smoke conformance fuzz-32 swarm-dst-proptest heavy-stress constrained-shuffled junit-scan"
        )
    );
    assert_eq!(disjoint.get("fuzz_target_seconds").copied(), Some("1200"));

    let replay_kv = super::render_phase_meta_kv(&super::PhaseMetaQuery {
        mode: T3Mode::QuietWindow,
        fuzz_mode: FuzzScope::Replay,
        cpus: 32,
        fuzz_target_count: 33,
        caller_fuzz_target_seconds: None,
        caller_fuzz_seconds: None,
    });
    assert!(replay_kv.lines().any(|l| l == "fuzz_target_seconds=0"));
}
