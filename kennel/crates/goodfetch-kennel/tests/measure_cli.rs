//! Integration tests for the fail-closed `goodfetch-kennel-measure` CLI
//! (Spec #4669 / #4683): verifies multi-sample JSON output compatibility with
//! Spec #4659 (`Metric<T>`, `HostIdentityHard`/`HostIdentitySoft`), redraw/IPC
//! and `os_signpost` parsers, and fail-closed non-zero exits on zero-sample,
//! permission-denied, and unsupported-platform probes.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test spawns the CLI executable and writes fixture files in a temp directory"
)]

use std::collections::BTreeMap;
use std::process::Command;

use goodfetch_kennel::measure::parsers::RusageSample;
use goodfetch_kennel::measure::schema::{
    HostIdentityHard, HostIdentitySoft, Metric, MissingReason, OptimizationFlag, PgoDisclosure,
    TransparentHugePagesState,
};
use goodfetch_kennel::measure::{
    EXIT_PROBE_DENIED_OR_FAILED, EXIT_ZERO_SAMPLES, FixtureProcessProbe, FixtureStreamProbe,
    MeasureReport, ProbeFixture, ReportStatus,
};

fn measure_bin() -> &'static str {
    env!("CARGO_BIN_EXE_goodfetch-kennel-measure")
}

fn sample_hard_identity() -> HostIdentityHard {
    HostIdentityHard {
        arch: "aarch64".to_owned(),
        os: "macOS 27.2 (26B123)".to_owned(),
        kernel: "Darwin 26.2.0".to_owned(),
        cpu_model: "Apple M4 Pro".to_owned(),
        cpu_stepping: None,
        cpu_microcode: None,
        logical_cpus: 14,
        smt_enabled: Some(false),
        numa_nodes: Some(1),
        physical_memory_bytes: Some(48 * 1024 * 1024 * 1024),
        cpu_governor: None,
        turbo_enabled: None,
        thp_state: TransparentHugePagesState::Unsupported,
        allocator: "system".to_owned(),
        build_profile: "release".to_owned(),
        pgo: PgoDisclosure::Disabled,
        symbol_ordering: OptimizationFlag::Disabled,
    }
}

fn sample_soft_identity() -> HostIdentitySoft {
    HostIdentitySoft {
        hardware: "Mac15,11".to_owned(),
        hostname: Some("apple-silicon-rehearsal.local".to_owned()),
        captured_at: Some("2026-12-13T00:00:00Z".to_owned()),
        transient_notes: BTreeMap::new(),
        pinned_versions: BTreeMap::from([("macmon".to_owned(), "0.5.0".to_owned())]),
        reproduction_command: "goodfetch-kennel-measure --mode rehearsal".to_owned(),
    }
}

#[test]
fn cli_emits_spec_4659_json_for_full_rehearsal_fixture() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture_path = dir.path().join("rehearsal-fixture.json");
    let fixture = ProbeFixture {
        host_identity_hard: Some(sample_hard_identity()),
        host_identity_soft: Some(sample_soft_identity()),
        processes: vec![FixtureProcessProbe::Samples {
            pid: 4242,
            samples: vec![
                RusageSample {
                    timestamp_ns: 0,
                    phys_footprint_bytes: 13_000_000,
                    user_time_ns: 0,
                    system_time_ns: 0,
                    pkg_idle_wakeups: 10,
                    interrupt_wakeups: 30,
                },
                RusageSample {
                    timestamp_ns: 5_000_000_000,
                    phys_footprint_bytes: 14_000_000,
                    user_time_ns: 10_000_000,
                    system_time_ns: 5_000_000,
                    pkg_idle_wakeups: 20,
                    interrupt_wakeups: 55,
                },
                RusageSample {
                    timestamp_ns: 10_000_000_000,
                    phys_footprint_bytes: 13_500_000,
                    user_time_ns: 18_000_000,
                    system_time_ns: 7_000_000,
                    pkg_idle_wakeups: 30,
                    interrupt_wakeups: 80,
                },
            ],
        }],
        macmon: FixtureStreamProbe::Ndjson {
            raw: r#"{"cpu_power":1.1,"gpu_power":0.2,"all_power":1.8,"sys_power":7.4,"temp":{"cpu_temp_avg":41.5,"gpu_temp_avg":37.0},"thermal_pressure":"nominal"}"#.to_owned(),
        },
        os_signpost: FixtureStreamProbe::Ndjson {
            raw: [
                r#"{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"begin","signpostID":1,"timestamp_ns":100000000,"launch_kind":"cold","profile_kind":"empty"}"#,
                r#"{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"end","signpostID":1,"timestamp_ns":260000000,"launch_kind":"cold","profile_kind":"empty"}"#,
                r#"{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"begin","signpostID":2,"timestamp_ns":300000000,"launch_kind":"warm","profile_kind":"returning"}"#,
                r#"{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"end","signpostID":2,"timestamp_ns":380000000,"launch_kind":"warm","profile_kind":"returning"}"#,
            ]
            .join("\n"),
        },
        redraw_ipc: FixtureStreamProbe::Ndjson {
            raw: [
                r#"{"timestamp_ns":1000000000,"kind":"redraw","duration_ns":4000000,"refresh_hz":120}"#,
                r#"{"timestamp_ns":1008333333,"kind":"redraw","duration_ns":5100000,"refresh_hz":120}"#,
                r#"{"timestamp_ns":1001000000,"kind":"ipc_roundtrip","duration_ns":900000}"#,
            ]
            .join("\n"),
        },
    };
    std::fs::write(
        &fixture_path,
        serde_json::to_string_pretty(&fixture).expect("serialize fixture"),
    )
    .expect("write fixture");

    let output = Command::new(measure_bin())
        .args(["--mode", "rehearsal", "--fixture"])
        .arg(&fixture_path)
        .output()
        .expect("run goodfetch-kennel-measure");

    assert!(
        output.status.success(),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: MeasureReport =
        serde_json::from_slice(&output.stdout).expect("parse MeasureReport JSON");
    assert_eq!(report.status, ReportStatus::Ok);
    assert_eq!(report.errors, Vec::<String>::new());
    assert_eq!(
        report.host_hard_hash,
        report.host_identity_hard.host_hard_hash()
    );
    assert_eq!(report.host_identity_soft.hardware, "Mac15,11");
    assert_eq!(report.processes.len(), 1);
    assert_eq!(
        report.processes[0].phys_footprint_peak_bytes,
        Metric::measured(14_000_000)
    );
    assert!(report.macmon.is_measured());
    assert!(report.os_signpost.is_measured());
    assert!(report.redraw_ipc.is_measured());
}

#[test]
fn cli_fails_closed_on_zero_samples_without_printing_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture_path = dir.path().join("zero-samples.json");
    let fixture = ProbeFixture {
        host_identity_hard: Some(sample_hard_identity()),
        host_identity_soft: Some(sample_soft_identity()),
        processes: vec![FixtureProcessProbe::ZeroSamples { pid: 555 }],
        macmon: FixtureStreamProbe::ZeroSamples,
        os_signpost: FixtureStreamProbe::NotApplicable,
        redraw_ipc: FixtureStreamProbe::NotApplicable,
    };
    std::fs::write(
        &fixture_path,
        serde_json::to_string_pretty(&fixture).expect("serialize"),
    )
    .expect("write");

    let output = Command::new(measure_bin())
        .args(["--fixture"])
        .arg(&fixture_path)
        .output()
        .expect("run goodfetch-kennel-measure");

    assert_eq!(output.status.code(), Some(i32::from(EXIT_ZERO_SAMPLES)));
    let report: MeasureReport =
        serde_json::from_slice(&output.stdout).expect("parse failure report JSON");
    assert_eq!(report.status, ReportStatus::Failed);
    assert_eq!(
        report.processes[0].phys_footprint_mean_bytes,
        Metric::Missing(MissingReason::NoSamplesCollected)
    );
    assert_eq!(
        report.processes[0].cpu_percent_mean,
        Metric::Missing(MissingReason::NoSamplesCollected)
    );
    assert_eq!(
        report.macmon,
        Metric::Missing(MissingReason::NoSamplesCollected)
    );
    assert_ne!(report.errors, Vec::<String>::new());
}

#[test]
fn cli_fails_closed_on_permission_denied_under_hardened_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture_path = dir.path().join("denied.json");
    let fixture = ProbeFixture {
        host_identity_hard: Some(sample_hard_identity()),
        host_identity_soft: Some(sample_soft_identity()),
        processes: vec![FixtureProcessProbe::Denied {
            pid: 777,
            detail: "EPERM: Hardened Runtime denied proc_pid_rusage".to_owned(),
        }],
        macmon: FixtureStreamProbe::Denied {
            detail: "IOReport permission denied".to_owned(),
        },
        os_signpost: FixtureStreamProbe::NotApplicable,
        redraw_ipc: FixtureStreamProbe::NotApplicable,
    };
    std::fs::write(
        &fixture_path,
        serde_json::to_string_pretty(&fixture).expect("serialize"),
    )
    .expect("write");

    let output = Command::new(measure_bin())
        .args(["--fixture"])
        .arg(&fixture_path)
        .output()
        .expect("run goodfetch-kennel-measure");

    assert_eq!(
        output.status.code(),
        Some(i32::from(EXIT_PROBE_DENIED_OR_FAILED))
    );
    let report: MeasureReport =
        serde_json::from_slice(&output.stdout).expect("parse denied report JSON");
    assert_eq!(report.status, ReportStatus::Failed);
    assert_eq!(
        report.processes[0].phys_footprint_mean_bytes,
        Metric::Denied
    );
    assert_eq!(report.processes[0].idlew_per_sec, Metric::Denied);
    assert_eq!(report.macmon, Metric::Denied);
    assert_ne!(report.errors, Vec::<String>::new());
}

#[cfg(not(target_os = "macos"))]
#[test]
fn cli_live_mode_fails_closed_on_non_macos_host() {
    use goodfetch_kennel::measure::EXIT_UNSUPPORTED_PLATFORM;

    let output = Command::new(measure_bin())
        .args(["--pid", "1", "--samples", "2", "--interval-ms", "1"])
        .output()
        .expect("run goodfetch-kennel-measure");

    assert_eq!(
        output.status.code(),
        Some(i32::from(EXIT_UNSUPPORTED_PLATFORM))
    );
    let report: MeasureReport =
        serde_json::from_slice(&output.stdout).expect("parse unsupported report JSON");
    assert_eq!(report.status, ReportStatus::Failed);
    assert_eq!(
        report.processes[0].phys_footprint_mean_bytes,
        Metric::Unsupported
    );
    assert_eq!(report.macmon, Metric::Unsupported);
}

#[test]
fn cli_rehearsal_mode_fails_closed_when_os_signpost_or_redraw_ipc_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture_path = dir.path().join("rehearsal-missing.json");
    let fixture = ProbeFixture {
        host_identity_hard: Some(sample_hard_identity()),
        host_identity_soft: Some(sample_soft_identity()),
        processes: vec![FixtureProcessProbe::Samples {
            pid: 4242,
            samples: vec![
                RusageSample {
                    timestamp_ns: 0,
                    phys_footprint_bytes: 13_000_000,
                    user_time_ns: 0,
                    system_time_ns: 0,
                    pkg_idle_wakeups: 10,
                    interrupt_wakeups: 30,
                },
                RusageSample {
                    timestamp_ns: 5_000_000_000,
                    phys_footprint_bytes: 13_500_000,
                    user_time_ns: 10_000_000,
                    system_time_ns: 5_000_000,
                    pkg_idle_wakeups: 20,
                    interrupt_wakeups: 55,
                },
            ],
        }],
        macmon: FixtureStreamProbe::Ndjson {
            raw: r#"{"cpu_power":1.1,"gpu_power":0.2,"all_power":1.8,"sys_power":7.4,"temp":{"cpu_temp_avg":41.5,"gpu_temp_avg":37.0},"thermal_pressure":"nominal"}"#.to_owned(),
        },
        os_signpost: FixtureStreamProbe::NotApplicable,
        redraw_ipc: FixtureStreamProbe::NotApplicable,
    };
    std::fs::write(
        &fixture_path,
        serde_json::to_string_pretty(&fixture).expect("serialize fixture"),
    )
    .expect("write fixture");

    let output = Command::new(measure_bin())
        .args(["--mode", "rehearsal", "--fixture"])
        .arg(&fixture_path)
        .output()
        .expect("run goodfetch-kennel-measure");

    assert_eq!(
        output.status.code(),
        Some(i32::from(EXIT_PROBE_DENIED_OR_FAILED)),
        "rehearsal mode must not exit 0 when os_signpost/redraw_ipc are missing"
    );
    let report: MeasureReport =
        serde_json::from_slice(&output.stdout).expect("parse failure report JSON");
    assert_eq!(report.status, ReportStatus::Failed);
    assert!(matches!(
        report.os_signpost,
        Metric::Missing(MissingReason::SourceUnavailable { .. })
    ));
    assert!(matches!(
        report.redraw_ipc,
        Metric::Missing(MissingReason::SourceUnavailable { .. })
    ));
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("os_signpost") && e.contains("rehearsal")),
        "expected os_signpost rehearsal error, got {:?}",
        report.errors
    );
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("redraw_ipc") && e.contains("rehearsal")),
        "expected redraw_ipc rehearsal error, got {:?}",
        report.errors
    );
}
