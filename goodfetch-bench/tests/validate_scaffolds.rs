//! End-to-end validation of all 5 cross-platform competitor ecosystem scaffolds
//! (`rust`, `node`, `python`, `go`, `http`) against the local Proving ground
//! (spec #4144, ticket #4172).

use goodfetch_bench::competitor::{
    default_scaffolds_dir, default_workspace_root, load_competitor_dir, resolve_executable_on_path,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};

#[test]
fn all_five_ecosystem_scaffolds_pass_manifest_validation() {
    let ws = default_workspace_root();
    let scaffolds = default_scaffolds_dir(&ws);
    for ecosystem in ["rust", "node", "python", "go", "http"] {
        let dir = scaffolds.join(ecosystem);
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
}

#[test]
fn installed_ecosystem_scaffolds_pass_full_validate_against_proving_ground() {
    let ws = default_workspace_root();
    let scaffolds = default_scaffolds_dir(&ws);
    let checks: [(&str, &str); 5] = [
        ("rust", "cargo"),
        ("node", "node"),
        ("python", if cfg!(windows) { "python" } else { "python3" }),
        ("go", "go"),
        ("http", if cfg!(windows) { "python" } else { "python3" }),
    ];

    let mut validated_any = 0usize;
    for (ecosystem, required_bin) in checks {
        if resolve_executable_on_path(required_bin).is_none() {
            continue;
        }
        let mut req = ValidateRequest::for_target(ecosystem);
        req.explicit_dir = Some(scaffolds.join(ecosystem));
        req.workspace_root = Some(ws.clone());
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
        validated_any += 1;
    }
    assert!(
        validated_any >= 1,
        "expected at least one scaffold toolchain (cargo/node/python3) to be installed"
    );
}
