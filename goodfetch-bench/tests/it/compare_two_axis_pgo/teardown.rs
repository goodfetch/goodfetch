//! Campaign exits must retain the dispatch that failed cleanup and stop the next.

use std::fs;
use std::path::Path;

use goodfetch_bench::MicroError;
use goodfetch_bench::compare::run_competitive_campaign_with_backend;
#[cfg(target_os = "linux")]
use goodfetch_bench::competitor::LifecycleKind;
use goodfetch_bench::trial_schema::{Layer3TrialRecord, parse_ndjson};
use rstest::rstest;

use super::{
    ExtractionCompareMockBackend as Backend, make_stub_compare_request,
    write_scenario_stub_competitor,
};

pub(crate) fn retained(out: &Path) -> Vec<Layer3TrialRecord> {
    assert!(!out.exists());
    let partial = fs::read_to_string(out.with_extension("partial.ndjson")).unwrap();
    let rows = parse_ndjson(&partial).unwrap();
    assert!(rows.iter().all(|row| !row.invalidation.is_valid()));
    rows
}

#[rstest]
#[case::reaped(0)]
#[case::still_live(2)]
fn cold_survivor_count_after_cleanup_controls_dispatch(#[case] remaining: u32) {
    let tmp = tempfile::tempdir().unwrap();
    let registry = tmp.path().join("registry");
    write_scenario_stub_competitor(&registry, "stub-extractor", &["extraction"]);
    let mut req = make_stub_compare_request(
        &registry,
        tmp.path(),
        vec!["stub-extractor".to_owned()],
        vec!["extraction".to_owned()],
        Some("attempts.ndjson"),
        "attempts.lock",
    );
    req.blocks = 2;
    let result = run_competitive_campaign_with_backend(&req, &Backend::AfterCleanup(remaining));
    let out = req.ndjson_out.unwrap();
    if remaining == 0 {
        result.unwrap();
        assert!(!out.with_extension("partial.ndjson").exists());
        let rows = parse_ndjson(&fs::read_to_string(out).unwrap()).unwrap();
        assert!(rows.len() >= 2);
        assert!(rows.iter().all(|row| row.verified_results == 2));
        return;
    }
    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let rows = retained(&out);
    let [failed] = rows.as_slice() else {
        panic!("expected exactly the completed dispatch");
    };
    assert_eq!(failed.surviving_children, remaining);
    assert_eq!(failed.verified_results, 0);
    assert_eq!(failed.usage.processes_observed, 1);
    let job = failed
        .provenance
        .as_ref()
        .unwrap()
        .workload
        .as_ref()
        .unwrap();
    assert_eq!(job.adapter_reported_success, Some(true));
    assert_eq!(job.traffic.as_ref().unwrap().case_requests, 2);
}

#[cfg(target_os = "linux")]
fn shutdown_request(tmp: &Path) -> goodfetch_bench::compare::CompareRequest {
    let mut req = make_stub_compare_request(
        &tmp.join("registry"),
        tmp,
        vec!["shutdown".to_owned()],
        vec!["raw".to_owned()],
        Some("trial.ndjson"),
        "trial.lock",
    );
    req.proving_ground_bin = goodfetch_test_support::tools().unwrap().proving_ground;
    req.blocks = 2;
    req.pages = 7;
    req
}

#[cfg(target_os = "linux")]
pub(crate) fn run_shutdown_campaign(
    tmp: &Path,
    lifecycle: LifecycleKind,
    warmups: u32,
) -> Result<(), MicroError> {
    let mut req = shutdown_request(tmp);
    req.lifecycle = lifecycle;
    req.warmup_iterations = warmups;
    run_competitive_campaign_with_backend(&req, &Backend::NativeDriver).map(drop)
}

#[cfg(target_os = "linux")]
#[rstest]
#[case::cold_success(LifecycleKind::Cold, 0, "cleanup", true, 1)]
#[case::cold_negative(LifecycleKind::Cold, 0, "negative_cleanup", false, 1)]
#[case::warm_success(LifecycleKind::Warm, 1, "cleanup", true, 2)]
#[case::warm_negative(LifecycleKind::Warm, 1, "negative_cleanup", false, 2)]
#[case::cold_null(LifecycleKind::Cold, 0, "negative_null", false, 4)]
#[case::warm_null(LifecycleKind::Warm, 1, "negative_null", false, 6)]
#[case::cold_delivered(LifecycleKind::Cold, 0, "success_null", true, 4)]
#[case::warm_delivered(LifecycleKind::Warm, 1, "success_null", true, 6)]
fn job_cleanup_controls_campaign_dispatch(
    #[case] lifecycle: LifecycleKind,
    #[case] warmups: u32,
    #[case] reply: &str,
    #[case] success: bool,
    #[case] dispatches: usize,
) {
    use std::path::PathBuf;

    use crate::common::driver::{PYTHON, python_controller};
    use crate::common::shutdown::{CLEANUP, DECLINED, install_at};

    python_controller(|| {
        let tmp = std::env::current_dir().unwrap();
        let arm = tmp.join("registry/shutdown");
        let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
        install_at(&arm, &python, lifecycle, reply, warmups + 1);

        let result = run_shutdown_campaign(&tmp, lifecycle, warmups);

        let out = tmp.join("trial.ndjson");
        let jobs = fs::read_to_string(arm.join("jobs")).unwrap();
        assert_eq!(jobs.lines().count(), dispatches, "{jobs}");
        assert!(jobs.lines().all(|job| job == lifecycle.label()));
        let rows = if matches!(reply, "negative_null" | "success_null") {
            result.unwrap();
            assert!(!out.with_extension("partial.ndjson").exists());
            let rows = parse_ndjson(&fs::read_to_string(out).unwrap()).unwrap();
            assert_eq!(rows.len(), 4);
            assert!(rows[1..].iter().all(|row| row.verified_results == 7));
            rows
        } else {
            let Err(MicroError::WorkerFailed { detail, .. }) = result else {
                panic!(
                    "expected job cleanup failure, got {:?}",
                    result.as_ref().err()
                )
            };
            let starts = fs::read_to_string(arm.join("starts")).unwrap();
            assert_eq!(starts.lines().count(), 1);
            assert!(detail.contains(CLEANUP), "{detail}");
            let rows = retained(&out);
            assert_eq!(rows.len(), 1);
            let reason = rows[0].failed_reason.as_ref().unwrap();
            assert!(reason.contains(CLEANUP), "{reason}");
            rows
        };
        let row = &rows[0];
        assert_eq!(row.lifecycle, lifecycle);
        assert_eq!(row.surviving_children, 0);
        assert!(!row.timed_out);
        assert!(row.usage.wall_seconds > 0.0);
        assert!(row.usage.processes_observed > 0);
        let workload = row.provenance.as_ref().unwrap().workload.as_ref().unwrap();
        assert_eq!(workload.verified_warmups, warmups);
        assert_eq!(workload.adapter_reported_success, Some(success));
        assert_eq!(workload.adapter_reported_browser_launch, Some(false));
        let client = workload.http_client.as_ref().unwrap();
        assert_eq!(client.page_attempts, Some(7));
        assert_eq!(workload.traffic.as_ref().unwrap().case_requests, 8);
        if !success {
            let reason = row.failed_reason.as_ref().unwrap();
            assert!(reason.contains(DECLINED), "{reason}");
        }
        let timing = row.delivery_timing.unwrap();
        assert_eq!(timing.first_result_ms, Some(1.0));
        assert_eq!(timing.last_consumed_ms, Some(7.0));
        if reply == "success_null" {
            assert_eq!(row.verified_results, 7);
            assert_eq!(timing.steady_rate_per_sec, Some(1000.0));
        } else {
            assert_eq!(row.verified_results, 0);
            assert_eq!(timing.steady_rate_per_sec, None);
        }
    });
}

#[cfg(target_os = "linux")]
mod warm {
    use std::fs;
    use std::path::PathBuf;

    use goodfetch_bench::competitor::LifecycleKind;
    use rstest::rstest;

    use super::{
        Backend, MicroError, parse_ndjson, retained, run_competitive_campaign_with_backend,
        shutdown_request,
    };
    use crate::common::driver::{PYTHON, python_controller};
    use crate::common::shutdown::{Inspection, assert_inspection, install, service};

    #[rstest]
    #[case::clean("clean", None, Backend::FullBody, 0)]
    #[case::quit_error("error", None, Backend::FullBody, 0)]
    #[case::ignored("ignore", None, Backend::FullBody, 1)]
    #[case::live_child("child", None, Backend::FullBody, 1)]
    #[case::leaked("clean", Some(Inspection::Leaked), Backend::FullBody, 1)]
    #[case::unchecked("clean", Some(Inspection::Failed), Backend::FullBody, 0)]
    #[case::no_runtime("clean", Some(Inspection::Unavailable), Backend::FullBody, 0)]
    #[case::host_error("clean", None, Backend::LostProbe, 0)]
    #[case::combined("error_with_child", Some(Inspection::Failed), Backend::LostProbe, 1)]
    fn campaign_shutdown_preserves_measured_work(
        #[case] exit: &str,
        #[case] inspection: Option<Inspection>,
        #[case] backend: Backend,
        #[case] survivors: u32,
    ) {
        python_controller(|| {
            let tmp = std::env::current_dir().unwrap();
            let registry = tmp.join("registry");
            let arm = registry.join("shutdown");
            let bin = tmp.join("bin");
            let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
            install(&arm, &python, exit);
            if let Some(outcome) = inspection {
                service(&arm, &bin, LifecycleKind::Warm, outcome);
            }
            let mut req = shutdown_request(&tmp);
            req.lifecycle = LifecycleKind::Warm;
            req.warmup_iterations = 1;

            let result = run_competitive_campaign_with_backend(&req, &backend);
            let host_failed = matches!(backend, Backend::LostProbe);
            let out = req.ndjson_out.unwrap();
            let starts = fs::read_to_string(arm.join("starts")).unwrap_or_else(|error| {
                panic!("no dispatch: {error}, {:?}", result.as_ref().err())
            });
            if exit == "clean" && inspection.is_none() {
                if host_failed {
                    assert!(matches!(result, Err(MicroError::Host(_))));
                    assert_eq!(starts, "warm\n");
                } else {
                    result.unwrap();
                    assert_eq!(starts, "warm\nwarm\n");
                    let rows = parse_ndjson(&fs::read_to_string(&out).unwrap()).unwrap();
                    assert_eq!(rows.len(), 4);
                    assert!(rows.iter().all(|row| row.verified_results == 7));
                }
                assert!(!out.with_extension("partial.ndjson").exists());
                return;
            }

            let Err(MicroError::WorkerFailed { detail, .. }) = result else {
                panic!("expected shutdown failure, got {:?}", result.as_ref().err())
            };
            assert_eq!(starts, "warm\n");
            if host_failed {
                assert!(detail.contains("lost probe"), "{detail}");
            }
            if exit != "clean" {
                assert!(detail.contains("quit"), "{detail}");
            }
            if let Some(outcome) = inspection {
                assert_inspection(&bin, outcome, Some(&detail));
            }

            // Do not charge the first, discarded iteration or a later cell.
            let rows = retained(&out);
            assert_eq!(rows.len(), if host_failed { 1 } else { 2 });
            for row in rows {
                assert_eq!(row.surviving_children, survivors);
                assert_eq!(row.verified_results, 0);
                assert!(!row.oracle_ok);
                assert!(!row.same_work_ok);
                let reason = row.failed_reason.unwrap();
                if exit != "clean" {
                    assert!(reason.contains("quit"), "{reason}");
                }
                if matches!(inspection, Some(Inspection::Failed)) {
                    assert!(reason.contains("inspection-failed"), "{reason}");
                }
                assert!(
                    row.delivery_timing
                        .is_none_or(|timing| timing.steady_rate_per_sec.is_none())
                );
                assert!(row.usage.wall_seconds > 0.0);
                let workload = row.provenance.unwrap().workload.unwrap();
                assert_eq!(workload.adapter_reported_success, Some(true));
                assert_eq!(workload.traffic.unwrap().case_requests, 8);
            }
        });
    }
}
