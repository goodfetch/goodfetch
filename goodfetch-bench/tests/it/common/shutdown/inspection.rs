//! A failed inspection must retain and clean every member already identified.

use std::fs;
use std::path::{Path, PathBuf};

use goodfetch_bench::MicroError;
use goodfetch_bench::competitor::{LifecycleKind, resolve_executable_on_path};
use goodfetch_bench::validate::ValidateReport;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::{install, install_driver, service_with_responses};
use crate::common::driver::{PYTHON, python_controller, validate};
use crate::compare_two_axis_pgo::teardown::{retained, run_shutdown_campaign};

fn validate_service(env: &TestEnv) -> ValidateReport {
    validate(
        env,
        "shutdown",
        env.folder(),
        &["--scenario", "raw", "--smoke-pages", "7"],
    )
}

#[rstest]
#[case::containers(
    LifecycleKind::Cold, 1,
    json!({"containers": "inspect-containers", "pods": ["one", "two", "two"],
           "pod=one": ["a", "b"], "pod=two": ["b", "c"]}),
    &["inspect-containers"], 3, &["rm -f --volumes -t 0 a b c", "pod rm -f -t 0 one two"]
)]
#[case::pods(
    LifecycleKind::Warm, 2,
    json!({"containers": ["a", "a"], "pods": "inspect-pods"}),
    &["inspect-pods"], 1, &["rm -f --volumes -t 0 a"]
)]
#[case::second_member(
    LifecycleKind::Cold, 1,
    json!({"containers": ["a"], "pods": ["one", "two"],
           "pod=one": ["a", "b"], "pod=two": "inspect-member"}),
    &["inspect-member"], 2, &["rm -f --volumes -t 0 a b", "pod rm -f -t 0 one two"]
)]
#[case::first_member(
    LifecycleKind::Warm, 2,
    json!({"pods": ["one", "two"], "pod=one": "inspect-member", "pod=two": ["c"]}),
    &["inspect-member"], 2, &["rm -f --volumes -t 0 c", "pod rm -f -t 0 one two"]
)]
#[case::both_lists(
    LifecycleKind::Cold, 1,
    json!({"containers": "inspect-containers", "pods": "inspect-pods"}),
    &["inspect-containers", "inspect-pods"], 0, &[]
)]
fn partial_inspection_stops_dispatch_and_removes_known_members(
    #[case] first: LifecycleKind,
    #[case] jobs: u32,
    #[case] responses: Value,
    #[case] diagnostics: &[&str],
    #[case] survivors: u32,
    #[case] removals: &[&str],
) {
    let env = TestEnv::new();
    let bin = env.folder().join("bin");
    let env = env.with_variable("PATH", bin.to_str().unwrap());
    let dir = env.folder();
    let python = resolve_executable_on_path("python3").unwrap();
    install(dir, &python, "clean");
    service_with_responses(dir, &bin, first, Some(responses));

    let report = validate_service(&env);

    let [cell] = report.scenarios.as_slice() else {
        panic!("expected dispatch to stop after the first lifecycle: {report:?}");
    };
    assert!(!report.passed);
    assert_eq!(cell.lifecycle, first);
    assert_eq!(cell.jobs_checked, jobs);
    assert_eq!(cell.surviving_children, survivors);
    let detail = cell.teardown_error.as_ref().unwrap();
    for diagnostic in diagnostics {
        assert!(detail.contains(diagnostic), "{detail}");
    }
    assert!(detail.contains("goodfetch.bench.run="), "{detail}");
    assert!(cell.violations.contains(detail));
    assert_eq!(report.violations, std::slice::from_ref(detail));
    let log = fs::read_to_string(bin.join("podman.log")).unwrap();
    let commands = log
        .lines()
        .filter(|line| line.contains("rm "))
        .collect::<Vec<_>>();
    assert_eq!(commands, removals, "{log}");
}

#[derive(Clone, Copy, Debug)]
enum Scan {
    Unlabelled,
    Unavailable,
    Clean,
    One,
    Two,
    Partial,
}

fn labelled_service(
    dir: &Path,
    python: &Path,
    bin: &Path,
    first: LifecycleKind,
    reported: u32,
    job: u32,
    scan: Scan,
) {
    install_driver(
        dir,
        python,
        first,
        &reported.to_string(),
        job,
        include_bytes!("../../../fixtures/labelled_service.py"),
    );
    let responses = match scan {
        Scan::Unlabelled => return,
        Scan::Unavailable => None,
        Scan::Clean => Some(json!({})),
        Scan::One => Some(json!({"containers": ["a"]})),
        Scan::Two => Some(json!({"containers": ["a", "b"]})),
        Scan::Partial => Some(json!({"containers": ["a", "b"], "pods": "inspect-pods"})),
    };
    service_with_responses(dir, bin, first, responses);
}

fn validation_env(first: LifecycleKind, reported: u32, scan: Scan) -> TestEnv {
    let env = TestEnv::new();
    let bin = env.folder().join("bin");
    let env = env.with_variable("PATH", bin.to_str().unwrap());
    let dir = env.folder();
    let python = resolve_executable_on_path("python3").unwrap();
    labelled_service(dir, &python, &bin, first, reported, 1, scan);
    env
}

#[test]
fn clean_service_allows_both_lifecycles() {
    let env = validation_env(LifecycleKind::Cold, 0, Scan::Clean);

    let report = validate_service(&env);

    assert!(report.passed, "{report:?}");
    assert_eq!(report.scenarios.len(), 2);
    let starts = fs::read_to_string(env.folder().join("starts")).unwrap();
    let jobs = fs::read_to_string(env.folder().join("jobs")).unwrap();
    assert_eq!(starts, "cold\nwarm\n");
    assert_eq!(jobs, "cold\nwarm\nwarm\n");
    for cell in report.scenarios {
        assert_eq!(cell.surviving_children, 0);
        assert!(cell.teardown_error.is_none());
    }
}

#[rstest]
#[case::cold_same(LifecycleKind::Cold, 1, Scan::One, 1)]
#[case::warm_same(LifecycleKind::Warm, 1, Scan::One, 1)]
#[case::guard_found_more(LifecycleKind::Cold, 1, Scan::Two, 2)]
#[case::driver_found_more(LifecycleKind::Warm, 2, Scan::One, 2)]
#[case::later_clean(LifecycleKind::Cold, 1, Scan::Clean, 1)]
#[case::later_failed(LifecycleKind::Warm, 1, Scan::Unavailable, 1)]
#[case::partial_scan(LifecycleKind::Cold, 1, Scan::Partial, 2)]
#[case::no_label(LifecycleKind::Warm, 1, Scan::Unlabelled, 1)]
fn validation_counts_each_service_once(
    #[case] first: LifecycleKind,
    #[case] reported: u32,
    #[case] scan: Scan,
    #[case] survivors: u32,
) {
    let env = validation_env(first, reported, scan);

    let report = validate_service(&env);

    let [cell] = report.scenarios.as_slice() else {
        panic!("expected one attempted lifecycle: {report:?}");
    };
    assert!(!report.passed);
    assert_eq!(cell.lifecycle, first);
    assert_eq!(cell.jobs_checked, 1);
    assert_eq!(cell.jobs[0].adapter_reported_success, Some(true));
    assert_eq!(cell.jobs[0].traffic.as_ref().unwrap().case_requests, 8);
    assert_eq!(cell.surviving_children, survivors);
    let detail = cell.teardown_error.as_ref().unwrap();
    assert!(detail.contains("reported by the driver"), "{detail}");
    if matches!(scan, Scan::Partial) {
        assert!(detail.contains("inspect-pods"), "{detail}");
    }
    assert_dispatches(env.folder(), first, 1);
}

fn assert_dispatches(dir: &Path, lifecycle: LifecycleKind, attempts: usize) {
    let starts = fs::read_to_string(dir.join("starts")).unwrap();
    assert_eq!(starts.trim(), lifecycle.label());
    let jobs = fs::read_to_string(dir.join("jobs")).unwrap();
    assert_eq!(jobs.lines().count(), attempts);
    assert!(jobs.lines().all(|job| job == lifecycle.label()));
}

#[rstest]
#[case::cold_same(LifecycleKind::Cold, 1, Scan::One, 0, 1, 1)]
#[case::warm_same(LifecycleKind::Warm, 1, Scan::One, 0, 1, 1)]
#[case::guard_found_more(LifecycleKind::Warm, 1, Scan::Two, 0, 1, 2)]
#[case::driver_found_more(LifecycleKind::Cold, 2, Scan::One, 0, 1, 2)]
#[case::later_clean(LifecycleKind::Warm, 1, Scan::Clean, 0, 1, 1)]
#[case::later_failed(LifecycleKind::Cold, 1, Scan::Unavailable, 0, 1, 1)]
#[case::partial_scan(LifecycleKind::Warm, 1, Scan::Partial, 0, 1, 2)]
#[case::no_label(LifecycleKind::Cold, 1, Scan::Unlabelled, 0, 1, 1)]
#[case::warm_final_scan(LifecycleKind::Warm, 0, Scan::Partial, 0, 2, 2)]
#[case::after_warmup(LifecycleKind::Warm, 2, Scan::One, 1, 1, 2)]
#[case::warm_no_label(LifecycleKind::Warm, 1, Scan::Unlabelled, 0, 1, 1)]
fn partial_ledger_counts_each_service_once(
    #[case] lifecycle: LifecycleKind,
    #[case] reported: u32,
    #[case] scan: Scan,
    #[case] warmups: u32,
    #[case] measured: usize,
    #[case] survivors: u32,
) {
    python_controller(|| {
        let tmp = std::env::current_dir().unwrap();
        let dir = tmp.join("registry/shutdown");
        let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
        labelled_service(
            &dir,
            &python,
            &tmp.join("bin"),
            lifecycle,
            reported,
            warmups + 1,
            scan,
        );

        let result = run_shutdown_campaign(&tmp, lifecycle, warmups);

        let Err(MicroError::WorkerFailed { detail, .. }) = result else {
            panic!("expected shutdown failure, got {result:?}");
        };
        assert_dispatches(
            &dir,
            lifecycle,
            measured + usize::try_from(warmups).unwrap(),
        );
        let rows = retained(&tmp.join("trial.ndjson"));
        assert_eq!(rows.len(), measured);
        for row in rows {
            assert_eq!(row.surviving_children, survivors);
            assert_eq!(row.verified_results, 0);
            assert!(!row.oracle_ok && !row.same_work_ok);
            assert!(
                row.delivery_timing
                    .is_none_or(|timing| timing.steady_rate_per_sec.is_none())
            );
            assert!(row.usage.wall_seconds > 0.0);
            let workload = row.provenance.unwrap().workload.unwrap();
            assert_eq!(workload.adapter_reported_success, Some(true));
            assert_eq!(workload.traffic.unwrap().case_requests, 8);
            let reason = row.failed_reason.unwrap();
            if reported > 0 {
                assert!(reason.contains("reported by the driver"), "{reason}");
            }
            if matches!(scan, Scan::Partial) {
                assert!(reason.contains("inspect-pods"), "{reason}");
                assert!(detail.contains("inspect-pods"), "{detail}");
            }
        }
    });
}
