//! End-to-end validation of all 5 cross-platform competitor ecosystem scaffolds
//! (`rust`, `node`, `python`, `go`, `http`) against the local Proving ground
//! (spec #4144, ticket #4172).

use goodfetch_bench::competitor::{
    LifecycleKind, default_scaffolds_dir, default_workspace_root, load_competitor_dir,
    resolve_executable_on_path,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use rstest::rstest;

use crate::skip_or_fail_missing_tool;

#[rstest]
#[case::rust("rust")]
#[case::node("node")]
#[case::python("python")]
#[case::go("go")]
#[case::http("http")]
fn ecosystem_scaffold_passes_manifest_validation(#[case] ecosystem: &str) {
    let ws = default_workspace_root();
    let dir = default_scaffolds_dir(&ws).join(ecosystem);
    let loaded = load_competitor_dir(&dir, &ws)
        .unwrap_or_else(|err| panic!("scaffold `{ecosystem}` manifest invalid: {err}"));
    assert_eq!(loaded.manifest.ecosystem.label(), ecosystem);
    assert!(
        loaded
            .manifest
            .scenarios
            .get("raw")
            .is_some_and(|c| c.supported && c.max_concurrency == Some(1))
    );
    assert!(
        loaded
            .manifest
            .scenarios
            .get("polite")
            .is_some_and(|c| c.supported && c.max_concurrency == Some(1))
    );
}

#[rstest]
#[case::rust("rust", "cargo")]
#[case::node("node", "node")]
#[case::python("python", if cfg!(windows) { "python" } else { "python3" })]
#[case::go("go", "go")]
#[case::http("http", if cfg!(windows) { "python" } else { "python3" })]
fn installed_ecosystem_scaffold_passes_validate_against_proving_ground(
    #[case] ecosystem: &str,
    #[case] required_bin: &str,
) {
    if resolve_executable_on_path(required_bin).is_none() {
        skip_or_fail_missing_tool(
            &format!("scaffold `{ecosystem}` validation"),
            &format!("required executable `{required_bin}` not found on PATH"),
        );
        return;
    }
    let ws = default_workspace_root();
    let mut req = ValidateRequest::for_target(ecosystem);
    req.explicit_dir = Some(default_scaffolds_dir(&ws).join(ecosystem));
    req.workspace_root = Some(ws);
    // Page seven in the raw graph requires a redirect within one dispatch.
    req.smoke_pages = 7;
    req.concurrency = 4;
    req.trial_timeout = std::time::Duration::from_millis(12_345);

    let report = validate_competitor(&req)
        .unwrap_or_else(|err| panic!("validate infrastructure error for `{ecosystem}`: {err}"));
    assert!(
        report.passed,
        "scaffold `{ecosystem}` failed validate:\nviolations={:?}\nscenarios={:#?}",
        report.violations, report.scenarios
    );
    // Both cold and warm lifecycles across raw and polite = 4 smoke checks.
    assert_eq!(
        report.scenarios.len(),
        4,
        "expected cold+warm x raw+polite for `{ecosystem}`"
    );
    for (scenario, lifecycle, jobs, requests) in [
        ("raw", LifecycleKind::Cold, 1, 8),
        ("raw", LifecycleKind::Warm, 2, 8),
        ("polite", LifecycleKind::Cold, 1, 7),
        ("polite", LifecycleKind::Warm, 2, 7),
    ] {
        let sc = report
            .scenarios
            .iter()
            .find(|sc| sc.scenario == scenario && sc.lifecycle == lifecycle)
            .unwrap_or_else(|| panic!("missing {ecosystem}/{scenario}/{lifecycle:?}"));
        assert_eq!(sc.jobs.len(), jobs, "{sc:#?}");
        for job in &sc.jobs {
            let client = job.http_client.as_ref().expect("native HTTP controls");
            let traffic = job.traffic.as_ref().expect("site receipts");
            assert_eq!(job.concurrency, 1);
            assert_eq!(client.settings.worker_limit, Some(1));
            assert_eq!(client.settings.request_timeout_ms, Some(12_345));
            assert_eq!(client.settings.retry_limit, Some(0));
            assert_eq!(client.settings.page_budget, None);
            assert_eq!(client.budget_rejections, None);
            assert_eq!(client.page_attempts, Some(7));
            assert_eq!(traffic.case_requests, requests);
            assert_eq!(job.observed_pages, 7);
        }
        assert!(
            sc.same_work_ok,
            "{ecosystem}/{} same_work failed",
            sc.scenario
        );
        assert!(sc.oracle_ok, "{ecosystem}/{} oracle failed", sc.scenario);
        assert!(
            sc.guarantees_ok,
            "{ecosystem}/{} guarantees failed",
            sc.scenario
        );
        assert_eq!(
            sc.surviving_children, 0,
            "{ecosystem}/{} left orphans",
            sc.scenario
        );
    }
}

// The same scaffold has a second, cold lifecycle. The marker is independent
// of the reported cell count and records each actual process start.
#[cfg(target_os = "linux")]
pub(crate) mod shutdown {
    use std::fs;

    use goodfetch_test_support::TestEnv;
    use rstest::rstest;

    use super::{LifecycleKind, resolve_executable_on_path};
    use crate::common::shutdown::{CLEANUP, DECLINED, Inspection, install_at};

    #[rstest]
    #[case::warm_success(LifecycleKind::Warm, "cleanup", true, "warm\n", &[CLEANUP])]
    #[case::warm_negative(LifecycleKind::Warm, "negative_cleanup", false, "warm\n", &[CLEANUP])]
    #[case::cold_success(LifecycleKind::Cold, "cleanup", true, "cold\n", &[CLEANUP])]
    #[case::cold_negative(LifecycleKind::Cold, "negative_cleanup", false, "cold\n", &[CLEANUP])]
    #[case::warm_null(LifecycleKind::Warm, "negative_null", false, "warm\nwarm\ncold\n", &[])]
    #[case::cold_null(LifecycleKind::Cold, "negative_null", false, "cold\nwarm\nwarm\n", &[])]
    #[case::cold_exit(LifecycleKind::Cold, "exit", true, "cold\n", &["23"])]
    #[case::cold_negative_exit(LifecycleKind::Cold, "negative_exit", false, "cold\n", &["23"])]
    #[case::cold_both(LifecycleKind::Cold, "cleanup_exit", true, "cold\n", &[CLEANUP, "23"])]
    fn job_cleanup_controls_validation_dispatch(
        #[case] first: LifecycleKind,
        #[case] reply: &str,
        #[case] success: bool,
        #[case] dispatches: &str,
        #[case] causes: &[&str],
    ) {
        let env = TestEnv::new();
        let dir = env.folder();
        let python = resolve_executable_on_path("python3").expect("Python for the adapter");
        install_at(dir, &python, first, reply, 1);

        let report = crate::common::driver::validate(
            &env,
            "shutdown",
            dir,
            &["--scenario", "raw", "--smoke-pages", "7"],
        );

        assert_eq!(fs::read_to_string(dir.join("jobs")).unwrap(), dispatches);
        assert!(!report.passed);
        let cell = &report.scenarios[0];
        assert_eq!(cell.lifecycle, first);
        assert!(!cell.passed);
        assert!(!cell.functional_smoke_ok);
        assert_eq!(cell.surviving_children, 0);
        let job = &cell.jobs[0];
        assert_eq!(job.adapter_reported_success, Some(success));
        assert_eq!(job.adapter_reported_pages, Some(7));
        assert_eq!(job.adapter_items, Some(7));
        assert_eq!(job.observed_pages, 7);
        assert_eq!(job.traffic.as_ref().unwrap().case_requests, 8);
        if !success {
            assert!(cell.violations.iter().any(|v| v.contains(DECLINED)));
        }
        if causes.is_empty() {
            assert!(cell.teardown_error.is_none());
            assert_eq!(report.scenarios.len(), 2);
            assert!(report.scenarios[1].passed);
        } else {
            let starts = fs::read_to_string(dir.join("starts")).unwrap();
            assert_eq!(starts.lines().count(), 1);
            assert_eq!(report.scenarios.len(), 1);
            assert_eq!(cell.jobs_checked, 1);
            assert_eq!(cell.jobs.len(), 1);
            let error = cell.teardown_error.as_ref().unwrap();
            for cause in causes {
                assert!(error.contains(cause), "{error}");
            }
            assert!(cell.violations.contains(error));
        }
    }

    #[test]
    fn a_cold_exit_before_any_reply_allows_the_next_lifecycle() {
        let env = TestEnv::new();
        let dir = env.folder();
        let python = resolve_executable_on_path("python3").expect("Python for the adapter");
        install_at(dir, &python, LifecycleKind::Cold, "no_reply", 1);

        let report = crate::common::driver::validate(
            &env,
            "shutdown",
            dir,
            &["--scenario", "raw", "--smoke-pages", "7"],
        );

        assert!(!report.passed);
        let [cold, warm] = report.scenarios.as_slice() else {
            panic!("expected both lifecycles");
        };
        assert!(!cold.passed);
        assert!(cold.teardown_error.is_none());
        assert_eq!(cold.jobs_checked, 1);
        assert_eq!(cold.jobs[0].adapter_reported_success, None);
        assert_eq!(cold.jobs[0].traffic.as_ref().unwrap().case_requests, 0);
        assert!(warm.passed);
        assert_eq!(
            fs::read_to_string(dir.join("starts")).unwrap(),
            "cold\nwarm\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("jobs")).unwrap(),
            "cold\nwarm\nwarm\n"
        );
    }

    #[rstest]
    #[case::lost_first("missing", &[(None, 7, 8)], "warm\n")]
    #[case::bad_second("malformed", &[(Some(true), 7, 8), (None, 7, 8)], "warm\n")]
    #[case::closed_first("closed", &[(Some(true), 7, 8), (None, 0, 0)], "warm\n")]
    #[case::decoded_negative("negative", &[(Some(false), 7, 8), (Some(true), 7, 8)], "warm\ncold\n")]
    fn warm_driver_shutdown_depends_on_a_complete_reply(
        #[case] exit: &str,
        #[case] expected: &[(Option<bool>, u64, u64)],
        #[case] starts: &str,
    ) {
        let env = TestEnv::new();
        let dir = env.folder();
        let python = resolve_executable_on_path("python3").expect("Python for the adapter");
        crate::common::shutdown::install(dir, &python, exit);
        let report = crate::common::driver::validate(
            &env,
            "shutdown",
            dir,
            &["--scenario", "raw", "--smoke-pages", "7"],
        );

        assert!(!report.passed);
        let cell = &report.scenarios[0];
        assert!(!cell.passed);
        assert!(!cell.functional_smoke_ok);
        assert_eq!(cell.jobs_checked as usize, expected.len());
        let replies: Vec<_> = cell
            .jobs
            .iter()
            .map(|job| {
                (
                    job.adapter_reported_success,
                    job.observed_pages,
                    job.traffic.as_ref().unwrap().case_requests,
                )
            })
            .collect();
        assert_eq!(replies, expected);
        if exit == "closed" {
            assert!(cell.teardown_error.is_none());
            assert_eq!(fs::read_to_string(dir.join("jobs")).unwrap(), "warm\n");
        }
        assert_eq!(fs::read_to_string(dir.join("starts")).unwrap(), starts);
        assert_eq!(report.scenarios.len(), starts.lines().count());
    }

    #[rstest]
    #[case::clean(LifecycleKind::Cold, Inspection::Clean, 0, 1)]
    #[case::cold_leak(LifecycleKind::Cold, Inspection::Leaked, 1, 1)]
    #[case::cold_failed(LifecycleKind::Cold, Inspection::Failed, 0, 1)]
    #[case::cold_unavailable(LifecycleKind::Cold, Inspection::Unavailable, 0, 1)]
    #[case::warm_leak(LifecycleKind::Warm, Inspection::Leaked, 1, 2)]
    #[case::warm_failed(LifecycleKind::Warm, Inspection::Failed, 0, 2)]
    fn late_container_inspection(
        #[case] first: LifecycleKind,
        #[case] outcome: Inspection,
        #[case] survivors: u32,
        #[case] checked: u32,
    ) {
        let env = TestEnv::new();
        let bin = env.folder().join("bin");
        let env = env.with_variable("PATH", bin.to_str().unwrap());
        let dir = env.folder();
        let python = resolve_executable_on_path("python3").expect("Python for the adapter");
        crate::common::shutdown::install(dir, &python, "clean");
        crate::common::shutdown::service(dir, &bin, first, outcome);

        let report = crate::common::driver::validate(
            &env,
            "shutdown",
            dir,
            &["--scenario", "raw", "--smoke-pages", "7"],
        );

        // No service telemetry is fabricated. Only a teardown failure can
        // interrupt the queue after the driver's otherwise valid reply.
        let cell = &report.scenarios[0];
        assert!(!report.passed);
        assert_eq!(cell.lifecycle, first);
        assert!(!cell.passed);
        assert!(!cell.functional_smoke_ok);
        assert_eq!(cell.surviving_children, survivors);
        assert_eq!(cell.jobs_checked, checked);
        assert_eq!(cell.jobs.len(), checked as usize);
        for job in &cell.jobs {
            assert_eq!(job.adapter_reported_success, Some(true));
            assert_eq!(job.traffic.as_ref().unwrap().case_requests, 8);
        }
        crate::common::shutdown::assert_inspection(&bin, outcome, cell.teardown_error.as_deref());
        let starts = fs::read_to_string(dir.join("starts")).unwrap();
        if matches!(outcome, Inspection::Clean) {
            assert_eq!(report.scenarios.len(), 2);
            assert_eq!(starts, "cold\nwarm\n");
        } else {
            assert_eq!(report.scenarios.len(), 1);
            assert_eq!(starts.lines().count(), 1);
            let failure = cell.teardown_error.as_ref().unwrap();
            assert!(cell.violations.contains(failure));
            assert_eq!(
                report.violations.iter().filter(|v| *v == failure).count(),
                1
            );
        }
    }

    #[rstest]
    #[case::clean("clean", true, &[])]
    #[case::quit_error("error", false, &["25"])]
    #[case::closed("closed", false, &["stdin"])]
    #[case::closed_error("closed_error", false, &["stdin", "25"])]
    fn warm_driver_shutdown(
        #[case] shutdown: &str,
        #[case] success: bool,
        #[case] causes: &[&str],
    ) {
        check_warm_shutdown(shutdown, success, 0, causes);
    }

    pub(crate) fn check_warm_shutdown(
        shutdown: &str,
        success: bool,
        survivors: u32,
        causes: &[&str],
    ) {
        let env = TestEnv::new();
        let dir = env.folder();
        let python = resolve_executable_on_path("python3").expect("Python for the adapter");
        install_at(dir, &python, LifecycleKind::Warm, shutdown, 2);
        let report = crate::common::driver::validate(
            &env,
            "shutdown",
            dir,
            &[
                "--scenario",
                "raw",
                "--smoke-pages",
                "7",
                "--timeout-secs",
                "5",
                "--guarantee-axis",
                "matched",
                "--compile-axis",
                "base",
            ],
        );

        assert_eq!(report.passed, success, "{report:#?}");
        let cell = &report.scenarios[0];
        assert_eq!(cell.lifecycle, LifecycleKind::Warm);
        assert_eq!(cell.jobs_checked, 2);
        assert_eq!(cell.jobs.len(), 2);
        for job in &cell.jobs {
            assert_eq!(job.adapter_reported_success, Some(true));
            assert_eq!(job.adapter_reported_pages, Some(7));
            assert_eq!(job.observed_pages, 7);
            assert_eq!(job.traffic.as_ref().unwrap().case_requests, 8);
        }
        assert_eq!(cell.passed, success);
        assert_eq!(cell.functional_smoke_ok, success);
        assert_eq!(cell.surviving_children, survivors);
        let starts = fs::read_to_string(dir.join("starts")).unwrap();
        if success {
            assert!(cell.teardown_error.is_none());
            assert_eq!(report.scenarios.len(), 2);
            assert_eq!(report.scenarios[1].lifecycle, LifecycleKind::Cold);
            assert_eq!(starts, "warm\ncold\n");
        } else {
            let error = cell.teardown_error.as_ref().unwrap();
            assert!(error.contains("quit"), "{error}");
            for cause in causes {
                assert!(error.contains(cause), "{error}");
            }
            assert!(cell.violations.contains(error));
            assert_eq!(report.scenarios.len(), 1);
            assert_eq!(starts, "warm\n");
            assert_eq!(
                fs::read_to_string(dir.join("jobs")).unwrap(),
                "warm\nwarm\n"
            );
        }
    }
}

// A read-only profile containing a file prevents an ordinary Linux user
// from removing the driver's scratch directory after the last page.
#[cfg(target_os = "linux")]
mod teardown {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use goodfetch_bench::competitor::LifecycleKind;
    use goodfetch_test_support::TestEnv;
    use rstest::rstest;

    use super::{
        default_scaffolds_dir, default_workspace_root, load_competitor_dir,
        resolve_executable_on_path,
    };

    fn install(env: &TestEnv, python: &Path, life: LifecycleKind, interrupt: &str) {
        let ws = default_workspace_root();
        let dir = default_scaffolds_dir(&ws).join("python");
        let mut manifest = load_competitor_dir(&dir, &ws).unwrap().manifest;
        // A broken teardown must also prevent the next lifecycle from launching.
        manifest.lifecycles = match life {
            LifecycleKind::Cold => vec![life, LifecycleKind::Warm],
            LifecycleKind::Warm => vec![life, LifecycleKind::Cold],
        };
        manifest.run_cmd.default = vec![
            python.to_str().unwrap().to_owned(),
            "-I".into(),
            "-S".into(),
            "{dir}/driver.py".into(),
            dir.join("adapter.py").to_str().unwrap().to_owned(),
            interrupt.to_owned(),
        ];
        fs::write(
            env.folder().join("competitor.toml"),
            toml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(
            env.folder().join("driver.py"),
            include_bytes!("../fixtures/locked_profile.py"),
        )
        .unwrap();
    }

    type Reply = (Option<bool>, Option<u64>, Option<bool>);
    const DELIVERED: Reply = (Some(true), Some(7), Some(false));
    const DECLINED: Reply = (Some(false), Some(7), Some(true));
    const UNANSWERED: Reply = (None, None, None);

    #[rstest]
    #[case::cold_reply(LifecycleKind::Cold, "none", &[DELIVERED])]
    #[case::cold_reported(LifecycleKind::Cold, "reported", &[DECLINED])]
    #[case::cold_reported_exit(LifecycleKind::Cold, "reported_exit", &[DECLINED])]
    #[case::warm_timeout(LifecycleKind::Warm, "1", &[UNANSWERED])]
    #[case::warm_second_timeout(LifecycleKind::Warm, "2", &[DELIVERED, UNANSWERED])]
    #[case::warm_quit(LifecycleKind::Warm, "none", &[DELIVERED, DELIVERED])]
    #[case::before_ready(LifecycleKind::Warm, "startup", &[])]
    fn failed_cleanup_retains_the_measured_job(
        #[case] life: LifecycleKind,
        #[case] interrupt: &str,
        #[case] expected: &[Reply],
    ) {
        if !crate::can_lock_trial_directory() {
            return;
        }
        let python = resolve_executable_on_path("python3").expect("Python for the adapter");
        let env = TestEnv::new();
        install(&env, &python, life, interrupt);
        let report = crate::common::driver::validate(
            &env,
            "scaffold-python",
            env.folder(),
            &[
                "--scenario",
                "raw",
                "--smoke-pages",
                "7",
                "--timeout-secs",
                "3",
            ],
        );

        let profiles: Vec<_> = fs::read_dir(env.folder().join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join("locked-profile"))
            .filter(|path| path.is_dir())
            .collect();
        for profile in &profiles {
            fs::set_permissions(profile, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!(profiles.len(), 1);
        assert!(!report.passed);
        let [cell] = report.scenarios.as_slice() else {
            panic!("expected one lifecycle")
        };
        assert_eq!(cell.lifecycle, life);
        assert!(!cell.passed);
        assert!(!cell.functional_smoke_ok);
        assert!(cell.teardown_error.is_some());
        assert_eq!(cell.surviving_children, 0);
        assert_eq!(cell.jobs_checked as usize, expected.len());
        let error = cell.teardown_error.as_ref().unwrap();
        assert!(
            error.contains("removing adapter temporary directory"),
            "{error}"
        );
        if interrupt == "reported_exit" {
            assert!(error.contains("23"), "{error}");
        }
        if matches!(interrupt, "reported" | "reported_exit") {
            assert!(error.contains("child exited with 17"), "{error}");
            assert!(
                cell.violations
                    .iter()
                    .any(|issue| issue.contains("job failed"))
            );
        }
        if expected.is_empty() {
            assert!(error.contains("startup failed before ready"), "{error}");
            assert_eq!(cell.observed_pages, 0);
        } else {
            assert_eq!(cell.observed_pages, 7);
        }
        let replies: Vec<_> = cell
            .jobs
            .iter()
            .map(|job| {
                (
                    job.adapter_reported_success,
                    job.adapter_reported_pages,
                    job.adapter_reported_browser_launch,
                )
            })
            .collect();
        assert_eq!(replies, expected);
        for job in &cell.jobs {
            assert_eq!(job.observed_pages, 7);
            assert_eq!(job.traffic.as_ref().unwrap().case_requests, 8);
        }
    }
}
