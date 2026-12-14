//! Integration tests for Level 3 anti-bot `W8` workload cell manifests and
//! live local Proving ground Rung 1 (`*.access.test`) validation (#4667, #4675).

use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_bench::antibot_w8::{W8_SCENARIO_NAME, validate_adr0150_wording};
use goodfetch_bench::competitor::{
    DeclaredGuarantee, GuaranteeAxis, LifecycleKind, discover_competitors,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use rstest::rstest;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("goodfetch-bench lives under workspace root")
        .to_path_buf()
}

#[test]
fn w8_antibot_manifests_declare_supported_and_http_only_unsupported_arms() {
    let root = workspace_root();
    let competitors_dir = root.join("goodfetch-bench/competitors");
    let discovered = discover_competitors(&competitors_dir, &root).expect("discover competitors");

    for arm in [
        "collie",
        "foxhound",
        "patchright",
        "camoufox",
        "playwright",
        "puppeteer",
        "puppeteer-stagehand",
    ] {
        let comp = discovered
            .iter()
            .find(|c| c.manifest.name == arm)
            .unwrap_or_else(|| panic!("expected competitor `{arm}` to be discovered"));
        let cap = comp
            .manifest
            .scenarios
            .get(W8_SCENARIO_NAME)
            .unwrap_or_else(|| panic!("`{arm}` manifest missing `[scenarios.{W8_SCENARIO_NAME}]`"));
        assert!(
            cap.supported,
            "`{arm}` must declare `scenarios.{W8_SCENARIO_NAME}.supported = true`"
        );
        assert!(
            cap.guarantees
                .contains(&DeclaredGuarantee::ExecutesJavaScript),
            "`{arm}` `{W8_SCENARIO_NAME}` must declare `executes-java-script`"
        );
    }

    for http_only_arm in ["firecrawl-local", "webclaw"] {
        let comp = discovered
            .iter()
            .find(|c| c.manifest.name == http_only_arm)
            .unwrap_or_else(|| panic!("expected HTTP-only competitor `{http_only_arm}`"));
        let cap = comp
            .manifest
            .scenarios
            .get(W8_SCENARIO_NAME)
            .unwrap_or_else(|| {
                panic!("`{http_only_arm}` manifest missing `[scenarios.{W8_SCENARIO_NAME}]`")
            });
        assert!(
            !cap.supported,
            "HTTP-only `{http_only_arm}` must declare `scenarios.{W8_SCENARIO_NAME}.supported = false`"
        );
        let reason = cap
            .not_supported_reason
            .as_deref()
            .unwrap_or_default()
            .trim();
        assert!(
            !reason.is_empty(),
            "HTTP-only `{http_only_arm}` must explain why `{W8_SCENARIO_NAME}` is unsupported"
        );
        let violations = validate_adr0150_wording(reason, http_only_arm);
        assert!(
            violations.is_empty(),
            "`{http_only_arm}` not_supported_reason violated ADR 0150: {violations:?}"
        );
    }
}

#[rstest]
#[case::collie_default("collie", GuaranteeAxis::Default)]
#[case::collie_matched("collie", GuaranteeAxis::Matched)]
#[case::foxhound_default("foxhound", GuaranteeAxis::Default)]
#[case::foxhound_matched("foxhound", GuaranteeAxis::Matched)]
fn w8_antibot_first_party_passes_live_rung1_validate(
    #[case] competitor: &str,
    #[case] guarantee_axis: GuaranteeAxis,
) {
    if !super::has_cached_chromium() {
        crate::skip_or_fail_missing_tool(
            &format!("W8 live Rung 1 validate ({competitor}/{guarantee_axis:?})"),
            "no cached Chromium found",
        );
        return;
    }

    let root = workspace_root();
    let dir = root.join("goodfetch-bench/competitors").join(competitor);
    let mut req = ValidateRequest::for_target(competitor);
    req.explicit_dir = Some(dir);
    req.workspace_root = Some(root);
    req.scenario_filter = Some(W8_SCENARIO_NAME.to_owned());
    req.guarantee_axis = guarantee_axis;
    req.smoke_pages = 3;
    req.trial_timeout = Duration::from_secs(90);

    let report = validate_competitor(&req).unwrap_or_else(|err| {
        panic!("validate infrastructure error for `{competitor}` W8 Rung 1: {err}")
    });
    assert!(
        report.manifest_ok,
        "`{competitor}` manifest failed: {:?}",
        report.violations
    );
    assert!(
        report.build_ok,
        "`{competitor}` build failed: {:?}",
        report.violations
    );
    assert!(
        report.passed,
        "`{competitor}` ({guarantee_axis:?}) failed live W8 Rung 1 validate:\nviolations={:?}\nscenarios={:#?}",
        report.violations, report.scenarios
    );
    assert_eq!(
        report.scenarios.len(),
        2,
        "expected both cold and warm lifecycles for `{competitor}` `{W8_SCENARIO_NAME}`"
    );
    for sc in &report.scenarios {
        assert_eq!(sc.scenario, W8_SCENARIO_NAME);
        assert!(
            matches!(sc.lifecycle, LifecycleKind::Cold | LifecycleKind::Warm),
            "unexpected lifecycle {:?}",
            sc.lifecycle
        );
        assert!(
            sc.same_work_ok,
            "`{competitor}`/{:?} same_work failed: {:?}",
            sc.lifecycle, sc.violations
        );
        assert!(
            sc.oracle_ok,
            "`{competitor}`/{:?} oracle failed: {:?}",
            sc.lifecycle, sc.violations
        );
        assert!(
            sc.guarantees_ok,
            "`{competitor}`/{:?} guarantees failed: {:?}",
            sc.lifecycle, sc.violations
        );
        assert!(
            sc.observed_pages >= 3,
            "expected >= 3 observed Rung 1 access pages, got {}",
            sc.observed_pages
        );
        assert_eq!(
            sc.surviving_children, 0,
            "`{competitor}`/{:?} left surviving child processes",
            sc.lifecycle
        );
    }
}
