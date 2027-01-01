//! Campaign exits must retain the dispatch that failed cleanup and stop the next.

use std::fs;
use std::path::Path;

use goodfetch_bench::MicroError;
use goodfetch_bench::compare::{CompareRequest, run_competitive_campaign_with_backend};
#[cfg(target_os = "linux")]
use goodfetch_bench::competitor::LifecycleKind;
use goodfetch_bench::trial_schema::{Layer3TrialRecord, parse_ndjson};
use goodfetch_test_support::TestEnv;
use rstest::rstest;

use super::{
    ExtractionCompareMockBackend as Backend, GuaranteeAxis, Refusal, make_stub_compare_request,
    write_scenario_stub_competitor,
};
#[cfg(target_os = "linux")]
use crate::common::shutdown::CLEANUP;

pub(crate) fn retained(out: &Path) -> Vec<Layer3TrialRecord> {
    assert!(!out.exists());
    let partial = fs::read_to_string(out.with_extension("partial.ndjson")).unwrap();
    let rows = parse_ndjson(&partial).unwrap();
    assert!(rows.iter().all(|row| !row.invalidation.is_valid()));
    rows
}

fn stub_request(tmp: &Path, scenario: &str) -> CompareRequest {
    let registry = tmp.join("registry");
    write_scenario_stub_competitor(&registry, "stub", &[scenario]);
    let mut req = make_stub_compare_request(
        &registry,
        tmp,
        vec!["stub".to_owned()],
        vec![scenario.to_owned()],
        Some("attempts.ndjson"),
        "attempts.lock",
    );
    req.proving_ground_bin = goodfetch_test_support::tools().unwrap().proving_ground;
    req.blocks = 2;
    req
}

#[rstest]
#[case::browser("browser", "verified=0/151, missing=151")]
#[case::extraction("extraction", "verified=0/2, missing=2")]
#[case::raw("raw", "verified=0/2, missing=2")]
#[case::handled("handled", "verified=0/2, missing=2")]
#[case::rendered("rendered", "verified=0/2, missing=2")]
fn partial_ledger_keeps_the_refusal_site_mismatch_and_worker_exit(
    #[case] scenario: &str,
    #[case] missing: &str,
) {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), scenario);
    let witness = refusal_and_exit(&req, GuaranteeAxis::Matched);
    assert!(
        witness.starts_with("server raw-visit witness (full log) failed: "),
        "{witness}"
    );
    assert_eq!(witness.matches(missing).count(), 1, "{witness}");
}

#[rstest]
#[case::matched(GuaranteeAxis::Matched)]
#[case::default(GuaranteeAxis::Default)]
fn zero_handled_visits_survive_compact_reporting_and_failed_shutdown(#[case] axis: GuaranteeAxis) {
    let env = TestEnv::new();
    let mut req = stub_request(env.folder(), "handled");
    req.pages = 1_000;
    // Enable Base × Default so it can be the first job before teardown stops dispatch.
    let path = req
        .registry_dir
        .as_ref()
        .unwrap()
        .join("stub/competitor.toml");
    let mut manifest: goodfetch_bench::competitor::CompetitorManifest =
        toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    manifest.profiles.base_default = Some(manifest.profiles.base_matched.clone());
    fs::write(&path, toml::to_string(&manifest).unwrap()).unwrap();
    req.include_base_default = axis == GuaranteeAxis::Default;

    let witness = refusal_and_exit(&req, axis);

    assert_eq!(
        witness,
        "server raw-visit witness (aggregated counters) failed (missing expected host `article.localhost`; \
         aggregate case_requests mismatch; aggregate case_200_visit_digest mismatch (identity or multiplicity))"
    );
}

fn refusal_and_exit(req: &CompareRequest, axis: GuaranteeAxis) -> String {
    // The driver includes the worker shutdown in both fields.
    let backend = Backend::Refused(Refusal {
        error: Some("opening refused; engine exited with exit status: 17"),
        teardown_error: Some("engine exited with exit status: 17"),
        ..Refusal::default()
    });

    let result = run_competitive_campaign_with_backend(req, &backend);

    let Err(MicroError::WorkerFailed { detail, .. }) = result else {
        panic!("expected failed shutdown, got {:?}", result.as_ref().err())
    };
    assert_eq!(
        detail,
        "driver reported a teardown failure: engine exited with exit status: 17"
    );
    let rows = retained(req.ndjson_out.as_ref().unwrap());
    let [failed] = rows.as_slice() else {
        panic!("expected only the first dispatch");
    };
    assert_eq!(failed.wall_ms, 10.0);
    assert_eq!(failed.window_ms, 10.0);
    assert!(!failed.timed_out);
    assert!(failed.witness_eligibility.is_eligible());
    assert_eq!(failed.key.guarantee_axis, axis);
    assert_eq!(failed.usage.wall_seconds, 0.01);
    assert_eq!(failed.usage.processes_observed, 1);
    assert_eq!(failed.verified_results, 0);
    assert_eq!(failed.false_success_count, 0);
    assert!(!failed.oracle_ok);
    assert!(!failed.same_work_ok);
    let job = failed
        .provenance
        .as_ref()
        .unwrap()
        .workload
        .as_ref()
        .unwrap();
    assert_eq!(job.adapter_reported_success, Some(false));
    assert_eq!(job.traffic.as_ref().unwrap().case_requests, 0);
    let reason = failed.failed_reason.as_deref().unwrap();
    let witness = reason
        .strip_prefix("opening refused; ")
        .and_then(|rest| rest.strip_suffix(&format!("; {detail}")))
        .unwrap_or_else(|| panic!("missing refusal or worker exit in {reason}"));
    assert_eq!(witness.matches("server raw-visit witness").count(), 1);
    assert!(!witness.contains("client"), "{reason}");
    assert!(!witness.contains("callback"), "{reason}");
    assert!(!witness.contains("browser"), "{reason}");
    assert!(!witness.contains("lifetime"), "{reason}");
    assert_eq!(reason.matches("opening refused").count(), 1, "{reason}");
    assert_eq!(reason.matches("exit status: 17").count(), 1, "{reason}");
    witness.to_owned()
}

#[rstest]
#[case::refused(
    Backend::Refused(Refusal { error: Some("opening refused"), ..Refusal::default() }),
    "opening refused"
)]
#[case::unspecified(Backend::Refused(Refusal::default()), "adapter reported ok=false")]
#[case::missing(
    Backend::MissingReply,
    "cold adapter did not write `--out` file (termination=Exited { code: Some(0) })"
)]
fn ordinary_cold_failures_keep_the_job_and_site_diagnostics_and_continue(
    #[case] backend: Backend,
    #[case] primary: &str,
) {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), "extraction");

    run_competitive_campaign_with_backend(&req, &backend).unwrap();

    let out = req.ndjson_out.unwrap();
    assert!(!out.with_extension("partial.ndjson").exists());
    let rows = parse_ndjson(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(rows.len(), 6, "two blocks on all three stub profiles");
    for row in rows {
        assert_eq!(row.verified_results, 0);
        let reason = row.failed_reason.unwrap();
        assert!(
            reason.starts_with(&format!(
                "{primary}; server raw-visit witness (full log) failed: verified=0/2, missing=2,"
            )),
            "{reason}"
        );
        assert!(!reason.contains("teardown"), "{reason}");
    }
}

const REPEATED_RAW_VISIT: &str = "opening refused; server raw-visit witness (full log) failed: \
    verified=1/2, missing=1, duplicates=1, missing_301=0, unexpected=0, forbidden=0, errors=0 \
    (duplicate `realistic.localhost/sites/2/1` (x2); missing `realistic.localhost/sites/2/2`)";

const NO_RAW_VISITS: &str = "server raw-visit witness (full log) failed: verified=0/2, missing=2, \
    duplicates=0, missing_301=0, unexpected=0, forbidden=0, errors=0 \
    (missing `realistic.localhost/sites/2/1`; missing `realistic.localhost/sites/2/2`)";

#[rstest]
#[case::duplicate_hides_a_missing_page(&[1, 1], REPEATED_RAW_VISIT)]
#[case::complete(&[1, 2], "opening refused")]
fn refused_raw_jobs_with_equal_traffic_keep_distinct_site_evidence(
    #[case] visits: &'static [u64],
    #[case] expected: &str,
) {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), "raw");
    let backend = Backend::Refused(Refusal {
        visits,
        error: Some("opening refused"),
        ..Refusal::default()
    });

    run_competitive_campaign_with_backend(&req, &backend).unwrap();

    let out = req.ndjson_out.unwrap();
    assert!(!out.with_extension("partial.ndjson").exists());
    let rows = parse_ndjson(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(rows.len(), 6);
    for row in rows {
        let job = row.provenance.unwrap().workload.unwrap();
        assert_eq!(job.traffic.unwrap().case_requests, 2);
        assert_eq!(job.adapter_reported_success, Some(false));
        assert_eq!((row.verified_results, row.false_success_count), (0, 0));
        assert!(!row.oracle_ok && !row.same_work_ok);
        assert_eq!(row.wall_ms, 10.0);
        assert_eq!(row.usage.wall_seconds, 0.01);
        assert_eq!(row.failed_reason.as_deref(), Some(expected));
    }
}

#[rstest]
#[case::handled("handled", &[1, 2])]
#[case::rendered("rendered", &[1, 2])]
#[case::extraction("extraction", &[1, 2])]
#[case::adaptive("auto", &[1, 1, 2])]
fn a_clean_site_does_not_add_client_complaints_to_a_refusal(
    #[case] scenario: &str,
    #[case] visits: &'static [u64],
) {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), scenario);
    let backend = Backend::Refused(Refusal {
        visits,
        error: Some("opening refused"),
        teardown_error: Some("exit 17"),
        ..Refusal::default()
    });

    let result = run_competitive_campaign_with_backend(&req, &backend);

    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let rows = retained(req.ndjson_out.as_ref().unwrap());
    assert_eq!(rows.len(), 1);
    assert!(rows[0].witness_eligibility.is_eligible());
    assert_eq!(rows[0].verified_results, 0);
    assert_eq!(
        rows[0].failed_reason.as_deref(),
        Some("opening refused; driver reported a teardown failure: exit 17")
    );
}

#[test]
fn a_refused_http_job_keeps_both_the_browser_launch_and_missing_visits() {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), "raw");
    let backend = Backend::Refused(Refusal {
        error: Some("opening refused"),
        browser_launched: true,
        teardown_error: Some("exit 17"),
        ..Refusal::default()
    });

    let result = run_competitive_campaign_with_backend(&req, &backend);

    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let rows = retained(req.ndjson_out.as_ref().unwrap());
    assert_eq!(rows.len(), 1);
    let failed = &rows[0];
    assert_eq!(
        (failed.verified_results, failed.false_success_count),
        (0, 0)
    );
    assert!(!failed.oracle_ok && !failed.same_work_ok);
    assert_eq!(failed.wall_ms, 10.0);
    assert_eq!(failed.usage.wall_seconds, 0.01);
    assert_eq!(failed.usage.processes_observed, 1);
    let expected = format!(
        "opening refused; browser launched on HTTP-only scenario `raw`; \
         {NO_RAW_VISITS}; driver reported a teardown failure: exit 17"
    );
    assert_eq!(failed.failed_reason.as_deref(), Some(expected.as_str()));
}

#[test]
fn a_foxhound_finish_refusal_keeps_one_close_and_an_independent_cleanup_failure() {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), "handled");
    let backend = Backend::Refused(Refusal {
        error: Some("finish-812; Foxhound close failed (abort-437)"),
        teardown_error: Some("Foxhound close failed (abort-437)"),
        surviving_children: 2,
        ..Refusal::default()
    });

    let result = run_competitive_campaign_with_backend(&req, &backend);

    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let rows = retained(req.ndjson_out.as_ref().unwrap());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].surviving_children, 2);
    assert_eq!(
        rows[0].failed_reason.as_deref(),
        Some(
            "finish-812; server raw-visit witness (full log) failed: verified=0/2, missing=2, \
             duplicates=0, missing_301=0, unexpected=0, forbidden=0, errors=0 \
             (missing `article.localhost/sites/2/1`; missing `article.localhost/sites/2/2`); \
             driver reported a teardown failure: Foxhound close failed (abort-437); \
             2 surviving child process(es) after cleanup"
        )
    );
}

#[rstest]
#[case::shutdown_only("exit 17", "")]
#[case::similar_text("refused before exit 17", "refused before exit 17; ")]
#[case::different_separator("refused. exit 17", "refused. exit 17; ")]
fn only_the_repeated_shutdown_is_removed_from_the_driver_diagnostic(
    #[case] error: &'static str,
    #[case] primary: &str,
) {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), "raw");
    let backend = Backend::Refused(Refusal {
        error: Some(error),
        teardown_error: Some("exit 17"),
        ..Refusal::default()
    });

    let result = run_competitive_campaign_with_backend(&req, &backend);

    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let rows = retained(req.ndjson_out.as_ref().unwrap());
    assert_eq!(rows.len(), 1);
    let expected = format!("{primary}{NO_RAW_VISITS}; driver reported a teardown failure: exit 17");
    assert_eq!(rows[0].failed_reason.as_deref(), Some(expected.as_str()));
}

#[rstest]
#[case::reaped(Backend::AfterCleanup(0), 0, None)]
#[case::still_live(
    Backend::AfterCleanup(2),
    2,
    Some("2 surviving child process(es) after cleanup")
)]
#[case::cancelled(
    Backend::CancelledAfterReply,
    0,
    Some("cold adapter failed after its reply: Cancelled")
)]
fn cold_survivor_count_after_cleanup_controls_dispatch(
    #[case] backend: Backend,
    #[case] remaining: u32,
    #[case] interruption: Option<&str>,
) {
    let env = TestEnv::new();
    let req = stub_request(env.folder(), "extraction");
    let result = run_competitive_campaign_with_backend(&req, &backend);
    let out = req.ndjson_out.unwrap();
    let Some(interruption) = interruption else {
        result.unwrap();
        assert!(!out.with_extension("partial.ndjson").exists());
        let rows = parse_ndjson(&fs::read_to_string(out).unwrap()).unwrap();
        assert!(rows.len() >= 2);
        assert!(rows.iter().all(|row| row.verified_results == 2));
        return;
    };
    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let rows = retained(&out);
    let [failed] = rows.as_slice() else {
        panic!("expected exactly the completed dispatch");
    };
    assert_eq!(failed.surviving_children, remaining);
    assert_eq!(failed.failed_reason.as_deref(), Some(interruption));
    assert_eq!(failed.verified_results, 0);
    assert_eq!(failed.usage.processes_observed, 1);
    assert_eq!(failed.usage.wall_seconds, 0.01);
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
#[case::cold_success(LifecycleKind::Cold, 0, "cleanup", true, true, 1, &[CLEANUP])]
#[case::cold_negative(LifecycleKind::Cold, 0, "negative_cleanup", false, false, 1, &[CLEANUP])]
#[case::warm_success(LifecycleKind::Warm, 1, "cleanup", true, true, 2, &[CLEANUP])]
#[case::warm_negative(LifecycleKind::Warm, 1, "negative_cleanup", false, false, 2, &[CLEANUP])]
#[case::cold_null(LifecycleKind::Cold, 0, "negative_null", false, false, 4, &[])]
#[case::warm_null(LifecycleKind::Warm, 1, "negative_null", false, false, 6, &[])]
#[case::cold_delivered(LifecycleKind::Cold, 0, "success_null", true, true, 4, &[])]
#[case::warm_delivered(LifecycleKind::Warm, 1, "success_null", true, true, 6, &[])]
#[case::cold_exit(LifecycleKind::Cold, 0, "exit", true, false, 1, &["23"])]
#[case::cold_negative_exit(LifecycleKind::Cold, 0, "negative_exit", false, false, 1, &["23"])]
#[case::cold_both(LifecycleKind::Cold, 0, "cleanup_exit", true, false, 1, &[CLEANUP, "23"])]
fn job_cleanup_controls_campaign_dispatch(
    #[case] lifecycle: LifecycleKind,
    #[case] warmups: u32,
    #[case] reply: &str,
    #[case] success: bool,
    #[case] witnesses_ok: bool,
    #[case] dispatches: usize,
    #[case] causes: &[&str],
) {
    use std::path::PathBuf;

    use crate::common::driver::{PYTHON, python_controller};
    use crate::common::shutdown::{DECLINED, install_at};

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
        let rows = if causes.is_empty() {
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
            let rows = retained(&out);
            assert_eq!(rows.len(), 1);
            let reason = rows[0].failed_reason.as_ref().unwrap();
            for cause in causes {
                assert!(detail.contains(cause), "{detail}");
                assert!(reason.contains(cause), "{reason}");
            }
            rows
        };
        let row = &rows[0];
        assert_eq!(row.lifecycle, lifecycle);
        // A driver can report cleanup trouble after a verified job. Its
        // witnesses survive even though the row earns no delivery credit.
        assert_eq!(row.oracle_ok, witnesses_ok);
        assert_eq!(row.same_work_ok, witnesses_ok);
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
#[test]
fn closing_stdin_after_one_reply_keeps_the_unanswered_warm_dispatch() {
    use std::path::PathBuf;

    use crate::common::driver::{PYTHON, python_controller};
    use crate::common::shutdown::install_at;

    python_controller(|| {
        let tmp = std::env::current_dir().unwrap();
        let arm = tmp.join("registry/shutdown");
        let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
        install_at(&arm, &python, LifecycleKind::Warm, "closed", 1);

        let result = run_shutdown_campaign(&tmp, LifecycleKind::Warm, 0);

        assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
        assert_eq!(fs::read_to_string(arm.join("starts")).unwrap(), "warm\n");
        assert_eq!(fs::read_to_string(arm.join("jobs")).unwrap(), "warm\n");
        let rows = retained(&tmp.join("trial.ndjson"));
        let [first, lost] = rows.as_slice() else {
            panic!("expected the completed job and the missed dispatch");
        };
        assert_eq!(first.verified_results, 7);
        assert_eq!(lost.verified_results, 0);
        assert_eq!(lost.surviving_children, 0);
        let first = first
            .provenance
            .as_ref()
            .unwrap()
            .workload
            .as_ref()
            .unwrap();
        let lost = lost.provenance.as_ref().unwrap().workload.as_ref().unwrap();
        assert_eq!(first.adapter_reported_success, Some(true));
        assert_eq!(first.traffic.as_ref().unwrap().case_requests, 8);
        assert_eq!(lost.adapter_reported_success, None);
        assert_eq!(lost.traffic.as_ref().unwrap().case_requests, 0);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn cold_failure_before_any_reply_charges_the_attempt_and_continues() {
    use std::path::PathBuf;

    use crate::common::driver::{PYTHON, python_controller};
    use crate::common::shutdown::install_at;

    python_controller(|| {
        let tmp = std::env::current_dir().unwrap();
        let arm = tmp.join("registry/shutdown");
        let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
        install_at(&arm, &python, LifecycleKind::Cold, "no_reply", 1);

        run_shutdown_campaign(&tmp, LifecycleKind::Cold, 0).unwrap();

        let out = tmp.join("trial.ndjson");
        assert!(!out.with_extension("partial.ndjson").exists());
        let rows = parse_ndjson(&fs::read_to_string(out).unwrap()).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].verified_results, 0);
        assert!(rows[0].usage.wall_seconds > 0.0);
        let job = rows[0]
            .provenance
            .as_ref()
            .unwrap()
            .workload
            .as_ref()
            .unwrap();
        assert_eq!(job.adapter_reported_success, None);
        assert_eq!(job.traffic.as_ref().unwrap().case_requests, 0);
        assert!(rows[1..].iter().all(|row| row.verified_results == 7));
        assert_eq!(
            fs::read_to_string(arm.join("jobs")).unwrap(),
            "cold\ncold\ncold\ncold\n"
        );
    });
}

#[cfg(target_os = "linux")]
pub(crate) mod warm {
    use std::fs;
    use std::path::PathBuf;

    use goodfetch_bench::competitor::LifecycleKind;
    use rstest::rstest;

    use super::{
        Backend, MicroError, parse_ndjson, retained, run_competitive_campaign_with_backend,
        shutdown_request,
    };
    use crate::common::driver::{PYTHON, python_controller};
    use crate::common::shutdown::{Inspection, assert_inspection, install_at, service};

    #[rstest]
    #[case::clean("clean", None, false, 0, None, &[])]
    #[case::quit_error("error", None, false, 0, Some((2, 1)), &["quit", "25"])]
    #[case::closed("closed", None, false, 0, Some((2, 1)), &["quit", "stdin"])]
    #[case::closed_error("closed_error", None, false, 0, Some((2, 1)), &["quit", "stdin", "25"])]
    #[case::leaked("clean", Some(Inspection::Leaked), false, 1, Some((2, 0)), &[])]
    #[case::unchecked("clean", Some(Inspection::Failed), false, 0, Some((2, 0)), &["inspection-failed"])]
    #[case::no_runtime("clean", Some(Inspection::Unavailable), false, 0, Some((2, 0)), &[])]
    #[case::host_error("clean", None, true, 0, None, &[])]
    fn campaign_shutdown_preserves_measured_work(
        #[case] exit: &str,
        #[case] inspection: Option<Inspection>,
        #[case] host_failed: bool,
        #[case] survivors: u32,
        #[case] partial: Option<(usize, u32)>,
        #[case] causes: &[&str],
    ) {
        check_campaign_shutdown(exit, inspection, host_failed, survivors, partial, causes);
    }

    pub(crate) fn check_campaign_shutdown(
        exit: &str,
        inspection: Option<Inspection>,
        host_failed: bool,
        survivors: u32,
        partial: Option<(usize, u32)>,
        causes: &[&str],
    ) {
        python_controller(|| {
            let tmp = std::env::current_dir().unwrap();
            let registry = tmp.join("registry");
            let arm = registry.join("shutdown");
            let bin = tmp.join("bin");
            let python = PathBuf::from(std::env::var_os(PYTHON).unwrap());
            install_at(&arm, &python, LifecycleKind::Warm, exit, 3);
            if let Some(outcome) = inspection {
                service(&arm, &bin, LifecycleKind::Warm, outcome);
            }
            let mut req = shutdown_request(&tmp);
            req.lifecycle = LifecycleKind::Warm;
            req.warmup_iterations = 1;

            let backend = if host_failed {
                Backend::LostProbe
            } else {
                Backend::NativeDriver
            };
            let result = run_competitive_campaign_with_backend(&req, &backend);
            let out = req.ndjson_out.unwrap();
            let starts = fs::read_to_string(arm.join("starts")).unwrap_or_else(|error| {
                panic!("no dispatch: {error}, {:?}", result.as_ref().err())
            });
            let Some((partial_rows, verified_warmups)) = partial else {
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
            };

            let Err(MicroError::WorkerFailed { detail, .. }) = result else {
                panic!("expected shutdown failure, got {:?}", result.as_ref().err())
            };
            assert_eq!(starts, "warm\n");
            if host_failed {
                assert!(detail.contains("lost probe"), "{detail}");
            }
            for cause in causes {
                assert!(detail.contains(cause), "{detail}");
            }
            if let Some(outcome) = inspection {
                assert_inspection(&bin, outcome, Some(&detail));
            }

            // Do not charge the first, discarded iteration or a later cell.
            let rows = retained(&out);
            assert_eq!(rows.len(), partial_rows);
            let jobs = fs::read_to_string(arm.join("jobs")).unwrap();
            assert_eq!(jobs.lines().count(), partial_rows + 1, "{jobs}");
            for row in rows {
                assert_eq!(row.surviving_children, survivors);
                assert_eq!(row.verified_results, 0);
                assert!(!row.oracle_ok);
                assert!(!row.same_work_ok);
                let reason = row.failed_reason.unwrap();
                for cause in causes {
                    assert!(reason.contains(cause), "{reason}");
                }
                assert!(
                    row.delivery_timing
                        .is_none_or(|timing| timing.steady_rate_per_sec.is_none())
                );
                if matches!(exit, "closed" | "closed_error") {
                    let timing = row.delivery_timing.unwrap();
                    assert_eq!(timing.first_result_ms, Some(1.0));
                    assert_eq!(timing.last_consumed_ms, Some(7.0));
                    assert!(row.usage.processes_observed > 0);
                }
                assert!(row.usage.wall_seconds > 0.0);
                let workload = row.provenance.unwrap().workload.unwrap();
                assert_eq!(workload.verified_warmups, verified_warmups);
                assert_eq!(workload.adapter_reported_success, Some(true));
                assert_eq!(workload.traffic.unwrap().case_requests, 8);
            }
        });
    }
}
