//! End-to-end CLI tests for the Collie `browser-cdp` Layer 1 brick family
//! (#4167), parameterized with `rstest` named cases.

use goodfetch_bench::schema::TrialMode;
use goodfetch_bench::types::ExecutionClass;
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
        work.get("C1.cdp_encodes").copied().unwrap_or(0) > 0,
        "{target} must drive real goodfetch-cdp::Connection producing C1.cdp_encodes: {work:?}"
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
