//! End-to-end CLI tests for the Collie `browser-cdp` Layer 1 brick family
//! (#4167), parameterized with `rstest` named cases.

use std::time::Duration;

use goodfetch_bench::competitor::{
    GuaranteeAxis, LifecycleKind, default_registry_dir, default_workspace_root,
};
use goodfetch_bench::schema::TrialMode;
use goodfetch_bench::types::ExecutionClass;
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use goodfetch_engine::browser_cache::{BuildPlatform, Platform};
use goodfetch_test_support::{BrowserCacheError, TestEnv, browser_cache};
use rstest::rstest;

use crate::run_and_parse;

#[rstest]
#[case::c1_encode_decode("browser-cdp/c1-encode-decode", 16)]
#[case::c2_isolated_world("browser-cdp/c2-isolated-world", 24)]
#[case::c3_guard_check("browser-cdp/c3-guard-check", 16)]
#[case::c5_fetch_vs_relay("browser-cdp/c5-fetch-vs-relay", 16)]
#[case::c7_page_spare_reuse("browser-cdp/c7-page-spare-reuse", 16)]
#[case::pool_recycle("browser-cdp/pool-recycle", 8)]
fn browser_cdp_brick_runs_real_goodfetch_cdp_in_counted_mode(
    #[case] target: &str,
    #[case] scale: u64,
) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert!(!counted.publishable);
    assert_eq!(counted.trials.len(), 1);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    assert_eq!(counted.trials[0].units_completed, scale);

    let work = &counted.trials[0]
        .counted
        .as_ref()
        .expect("counted")
        .counted_work;
    assert!(
        work.get("C1.encodes").copied().unwrap_or(0) > 0,
        "{target} must drive real goodfetch-cdp::Connection producing C1.encodes: {work:?}"
    );

    if target == "browser-cdp/c2-isolated-world" {
        assert_eq!(
            counted.trials[0]
                .extra
                .get("worlds_per_document")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
    }
    if target == "browser-cdp/pool-recycle" {
        assert_eq!(
            counted.trials[0]
                .extra
                .get("browsers_recycled")
                .and_then(serde_json::Value::as_u64),
            Some(scale)
        );
    }
}

#[test]
fn browser_cdp_c7_runs_in_wall_mode_and_discloses_chrome_status() {
    let wall = run_and_parse(&[
        "micro",
        "browser-cdp/c7-page-spare-reuse",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "4",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
    assert!(
        wall.trials[0].extra.contains_key("chrome_available"),
        "wall mode must explicitly disclose whether pinned Chrome for Testing was used"
    );
}

#[rstest]
#[case::matched(GuaranteeAxis::Matched)]
#[case::default_axis(GuaranteeAxis::Default)]
fn foxhound_rendered_scenario_passes_live_validate_against_proving_ground(
    #[case] guarantee_axis: GuaranteeAxis,
) {
    // Cleanly skip on platforms without a pinned Chrome for Testing build
    // (such as linux-arm64 and musl Release suite cells).
    if Platform::current()
        .build_platform()
        .and_then(BuildPlatform::chrome_for_testing_executable)
        .is_none()
    {
        return;
    }

    let env = TestEnv::new();
    let isolated_browsers_path = match browser_cache(&env) {
        Ok(root) => root,
        Err(BrowserCacheError::NoBuild) => return,
        Err(BrowserCacheError::NotInstalled(path)) => {
            crate::skip_or_fail_missing_tool(
                "foxhound rendered validate",
                &format!(
                    "Playwright Chrome for Testing not installed at {}",
                    path.display()
                ),
            );
            return;
        }
        Err(err) => panic!("failed to stage isolated pinned browser cache: {err}"),
    };

    let ws = default_workspace_root();
    let registry = default_registry_dir(&ws);
    let mut req = ValidateRequest::for_target("foxhound");
    req.workspace_root = Some(ws);
    req.registry_dir = Some(registry);
    req.smoke_pages = 5;
    req.guarantee_axis = guarantee_axis;
    req.scenario_filter = Some("rendered".to_owned());
    req.trial_timeout = Duration::from_secs(60);
    req.browsers_path = Some(isolated_browsers_path);

    let report = validate_competitor(&req).expect("foxhound rendered validate run");
    assert!(
        report.passed,
        "foxhound rendered ({guarantee_axis:?}) validate failed:\nviolations={:?}\nscenarios={:#?}",
        report.violations, report.scenarios
    );
    assert_eq!(
        report.scenarios.len(),
        2,
        "expected both cold and warm lifecycles for rendered: {:#?}",
        report.scenarios
    );
    assert!(
        report
            .scenarios
            .iter()
            .any(|s| s.lifecycle == LifecycleKind::Cold)
    );
    assert!(
        report
            .scenarios
            .iter()
            .any(|s| s.lifecycle == LifecycleKind::Warm)
    );
    for scenario in &report.scenarios {
        assert_eq!(scenario.scenario, "rendered");
        assert!(scenario.same_work_ok);
        assert!(scenario.oracle_ok);
        assert!(scenario.guarantees_ok);
        assert_eq!(scenario.surviving_children, 0);
        assert!(scenario.observed_pages >= 5);
    }
}
