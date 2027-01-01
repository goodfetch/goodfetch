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

    fn install(env: &TestEnv, python: &Path, life: LifecycleKind, interrupt_at: u32) {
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
            interrupt_at.to_string(),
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
    const UNANSWERED: Reply = (None, None, None);

    #[rstest]
    #[case::cold_reply(LifecycleKind::Cold, 0, &[DELIVERED])]
    #[case::warm_timeout(LifecycleKind::Warm, 1, &[UNANSWERED])]
    #[case::warm_second_timeout(LifecycleKind::Warm, 2, &[DELIVERED, UNANSWERED])]
    #[case::warm_quit(LifecycleKind::Warm, 0, &[DELIVERED, DELIVERED])]
    fn failed_cleanup_retains_the_measured_job(
        #[case] life: LifecycleKind,
        #[case] interrupt_at: u32,
        #[case] expected: &[Reply],
    ) {
        if !crate::can_lock_trial_directory() {
            return;
        }
        let Some(python) = resolve_executable_on_path("python3") else {
            crate::skip_or_fail_missing_tool("profile cleanup", "python3 unavailable");
            return;
        };
        let env = TestEnv::new();
        install(&env, &python, life, interrupt_at);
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
        assert_eq!(cell.observed_pages, 7);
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
