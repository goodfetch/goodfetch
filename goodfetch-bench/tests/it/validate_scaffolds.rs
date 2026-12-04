//! End-to-end validation of all 5 cross-platform competitor ecosystem scaffolds
//! (`rust`, `node`, `python`, `go`, `http`) against the local Proving ground
//! (spec #4144, ticket #4172).

use goodfetch_bench::competitor::{
    default_scaffolds_dir, default_workspace_root, load_competitor_dir, resolve_executable_on_path,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use rstest::rstest;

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
            .is_some_and(|c| c.supported)
    );
    assert!(
        loaded
            .manifest
            .scenarios
            .get("polite")
            .is_some_and(|c| c.supported)
    );
}

fn require_all_scaffolds() -> bool {
    std::env::var("GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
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
        assert!(
            !require_all_scaffolds(),
            "GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1: required executable `{required_bin}` for scaffold `{ecosystem}` is missing from PATH"
        );
        tracing::warn!(
            ecosystem,
            required_bin,
            "skipping scaffold validation: required executable not found on PATH (set GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1 to fail closed)"
        );
        return;
    }
    let ws = default_workspace_root();
    let mut req = ValidateRequest::for_target(ecosystem);
    req.explicit_dir = Some(default_scaffolds_dir(&ws).join(ecosystem));
    req.workspace_root = Some(ws);
    req.smoke_pages = 5;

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
    for sc in &report.scenarios {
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
