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
