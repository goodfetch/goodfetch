//! Integration tests for Spec `#4667` late-2026 competitor cohort:
//! - `#4670`: crawl & extraction adapters (`scrapling`, `crawl4ai`, `colly`).
//! - `#4671`: browser, agent, and MCP adapters (`agent-browser`, `browser-use`,
//!   `playwright-mcp`, `playwright-cli`, `chrome-devtools-mcp`, `patchright`,
//!   `camoufox`).

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::time::Duration;

use goodfetch_bench::competitor::{
    COMPETITOR_LICENSES_FILE, CompetitorTier, DeclaredGuarantee, GuaranteeAxis, LifecycleKind,
    discover_competitors, load_competitor_dir, resolve_executable_on_path,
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
fn late_2026_crawl_competitors_discover_and_validate_manifests() {
    let root = workspace_root();
    let competitors_dir = root.join("goodfetch-bench/competitors");
    let discovered = discover_competitors(&competitors_dir, &root).expect("discover competitors");

    for (name, expected_ecosystem, expected_lockfile) in [
        ("scrapling", "python", "uv.lock"),
        ("crawl4ai", "python", "uv.lock"),
        ("colly", "go", "go.sum"),
    ] {
        let comp = discovered
            .iter()
            .find(|c| c.manifest.name == name)
            .unwrap_or_else(|| panic!("competitor `{name}` must be discovered in registry"));
        assert_eq!(
            comp.manifest.tier,
            CompetitorTier::Full,
            "`{name}` must live in tier = full so tier = core remains the exact 8 core arms"
        );
        assert_eq!(comp.manifest.ecosystem.label(), expected_ecosystem);
        assert_eq!(comp.manifest.lockfile, expected_lockfile);
        assert!(
            comp.dir.join(&comp.manifest.lockfile).is_file(),
            "`{name}` lockfile `{expected_lockfile}` must exist on disk"
        );
        let licenses_path = comp.dir.join(COMPETITOR_LICENSES_FILE);
        assert!(
            licenses_path.is_file(),
            "`{name}` must ship `{COMPETITOR_LICENSES_FILE}`"
        );
        let licenses_raw =
            std::fs::read_to_string(&licenses_path).expect("read competitor licenses.toml");
        let parsed_licenses: toml::Value =
            toml::from_str(&licenses_raw).expect("parse competitor licenses.toml as TOML");
        assert!(
            parsed_licenses.is_table(),
            "`{name}` licenses.toml must be a valid TOML table"
        );
        assert!(
            comp.manifest.lifecycles.contains(&LifecycleKind::Cold)
                && comp.manifest.lifecycles.contains(&LifecycleKind::Warm),
            "`{name}` must support both cold and warm lifecycles"
        );
        assert!(
            comp.manifest.profiles.base_default.is_some()
                && comp.manifest.profiles.peak_default.is_some(),
            "`{name}` must declare Default axis profiles alongside Matched profiles"
        );
        for scenario in ["raw", "polite", "realistic", "handled", "extraction"] {
            let cap = comp
                .manifest
                .scenarios
                .get(scenario)
                .unwrap_or_else(|| panic!("`{name}` missing scenario `{scenario}`"));
            assert!(cap.supported, "`{name}` must support scenario `{scenario}`");
            assert!(
                cap.guarantees.contains(&DeclaredGuarantee::NoBrowserOnHttp),
                "`{name}` scenario `{scenario}` must declare no-browser-on-http"
            );
        }
        assert!(
            comp.manifest.scenarios["polite"]
                .guarantees
                .contains(&DeclaredGuarantee::RespectsRobotsTxt),
            "`{name}` polite scenario must declare respects-robots-txt"
        );
        assert!(
            comp.manifest.scenarios["extraction"]
                .guarantees
                .contains(&DeclaredGuarantee::ExtractsMainContent),
            "`{name}` extraction scenario must declare extracts-main-content"
        );
    }
}

#[test]
fn late_2026_browser_agent_mcp_competitors_discover_and_validate_manifests() {
    let root = workspace_root();
    let competitors_dir = root.join("goodfetch-bench/competitors");
    let discovered = discover_competitors(&competitors_dir, &root).expect("discover competitors");

    for (name, expected_ecosystem, expected_lockfile, expected_scenarios) in [
        (
            "agent-browser",
            "node",
            "pnpm-lock.yaml",
            &["rendered", "browser"][..],
        ),
        (
            "playwright-mcp",
            "node",
            "pnpm-lock.yaml",
            &["rendered", "browser"][..],
        ),
        (
            "playwright-cli",
            "node",
            "../playwright-mcp/pnpm-lock.yaml",
            &["rendered", "browser"][..],
        ),
        (
            "chrome-devtools-mcp",
            "node",
            "pnpm-lock.yaml",
            &["rendered", "browser"][..],
        ),
        (
            "browser-use",
            "python",
            "uv.lock",
            &["rendered", "browser"][..],
        ),
        (
            "patchright",
            "python",
            "uv.lock",
            &["rendered", "browser"][..],
        ),
        (
            "camoufox",
            "python",
            "uv.lock",
            &["rendered", "browser"][..],
        ),
    ] {
        let comp = discovered
            .iter()
            .find(|c| c.manifest.name == name)
            .unwrap_or_else(|| panic!("competitor `{name}` must be discovered in registry"));
        assert_eq!(
            comp.manifest.tier,
            CompetitorTier::Full,
            "`{name}` must live in tier = full so tier = core remains the exact 8 core arms"
        );
        assert_eq!(comp.manifest.ecosystem.label(), expected_ecosystem);
        assert_eq!(comp.manifest.lockfile, expected_lockfile);
        assert!(
            comp.dir.join(&comp.manifest.lockfile).is_file(),
            "`{name}` lockfile `{expected_lockfile}` must exist on disk"
        );
        let licenses_path = comp.dir.join(COMPETITOR_LICENSES_FILE);
        assert!(
            licenses_path.is_file(),
            "`{name}` must ship `{COMPETITOR_LICENSES_FILE}`"
        );
        let licenses_raw =
            std::fs::read_to_string(&licenses_path).expect("read competitor licenses.toml");
        let parsed_licenses: toml::Value =
            toml::from_str(&licenses_raw).expect("parse competitor licenses.toml as TOML");
        assert!(
            parsed_licenses.is_table(),
            "`{name}` licenses.toml must be a valid TOML table"
        );
        assert!(
            comp.manifest.lifecycles.contains(&LifecycleKind::Cold)
                && comp.manifest.lifecycles.contains(&LifecycleKind::Warm),
            "`{name}` must support both cold and warm lifecycles"
        );
        assert!(
            comp.manifest.profiles.base_default.is_some()
                && comp.manifest.profiles.peak_default.is_some(),
            "`{name}` must declare Default axis profiles alongside Matched profiles"
        );
        for scenario in expected_scenarios {
            let cap = comp
                .manifest
                .scenarios
                .get(*scenario)
                .unwrap_or_else(|| panic!("`{name}` missing scenario `{scenario}`"));
            assert!(cap.supported, "`{name}` must support scenario `{scenario}`");
            assert!(
                cap.guarantees
                    .contains(&DeclaredGuarantee::ExecutesJavaScript),
                "`{name}` scenario `{scenario}` must declare executes-java-script"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn chrome_devtools_mcp_always_passes_telemetry_opt_out_flags() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = workspace_root();
    let adapter_src = root.join("goodfetch-bench/competitors/chrome-devtools-mcp/adapter.mjs");
    assert!(
        adapter_src.is_file(),
        "chrome-devtools-mcp adapter.mjs must exist"
    );

    // Production adapter must not expose a test-only --print-mcp-args seam.
    let legacy_probe = Command::new("node")
        .arg(&adapter_src)
        .arg("--print-mcp-args")
        .output()
        .expect("invoke chrome-devtools-mcp adapter with legacy flag");
    assert!(
        !legacy_probe.status.success(),
        "test-only --print-mcp-args flag must be removed from production adapter.mjs"
    );

    // Verify telemetry opt-out flags at the real child-process launch boundary by
    // placing a recording `node_modules/.bin/chrome-devtools-mcp` shim next to a
    // copy of `adapter.mjs` and its shared `scaffolds/node/runtime.mjs` module in
    // a temporary directory mirroring the workspace layout.
    let tmp = tempfile::tempdir().expect("tempdir for chrome-devtools-mcp launch test");
    let adapter_dir = tmp.path().join("competitors/chrome-devtools-mcp");
    std::fs::create_dir_all(&adapter_dir).expect("create fake adapter dir");
    let adapter_copy = adapter_dir.join("adapter.mjs");
    std::fs::copy(&adapter_src, &adapter_copy).expect("copy adapter.mjs");

    let runtime_src = root.join("goodfetch-bench/scaffolds/node/runtime.mjs");
    let runtime_dir = tmp.path().join("scaffolds/node");
    std::fs::create_dir_all(&runtime_dir).expect("create fake runtime dir");
    std::fs::copy(&runtime_src, runtime_dir.join("runtime.mjs")).expect("copy runtime.mjs");

    let bin_dir = adapter_dir.join("node_modules/.bin");
    std::fs::create_dir_all(&bin_dir).expect("create fake node_modules/.bin");
    let capture_path = tmp.path().join("captured-launch.json");
    let fake_mcp = bin_dir.join("chrome-devtools-mcp");
    let fake_mcp_script = format!(
        "#!/usr/bin/env node\n\
         const fs = require('node:fs');\n\
         fs.writeFileSync({}, JSON.stringify({{\n\
           argv: process.argv.slice(2),\n\
           noUsageEnv: process.env.CHROME_DEVTOOLS_MCP_NO_USAGE_STATISTICS ?? null,\n\
         }}));\n\
         process.exit(1);\n",
        serde_json::to_string(&capture_path.to_string_lossy().as_ref()).expect("encode path")
    );
    std::fs::write(&fake_mcp, fake_mcp_script).expect("write fake chrome-devtools-mcp");
    std::fs::set_permissions(&fake_mcp, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake chrome-devtools-mcp");

    let fake_chrome = tmp.path().join("fake-chrome");
    std::fs::write(&fake_chrome, "#!/bin/sh\necho 'Chromium 136.0.7103.0'\n")
        .expect("write fake chrome");
    std::fs::set_permissions(&fake_chrome, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake chrome");

    let spec_path = tmp.path().join("spec.json");
    let out_path = tmp.path().join("out.json");
    let spec_json = serde_json::json!({
        "scenario": "rendered",
        "seed_url": "http://127.0.0.1:18080/",
        "expected_pages": 1,
        "timeout_ms": 5000,
        "proving_ground_addr": "127.0.0.1:18080",
    });
    std::fs::write(
        &spec_path,
        serde_json::to_vec(&spec_json).expect("encode spec"),
    )
    .expect("write spec.json");

    let _output = Command::new("node")
        .arg(&adapter_copy)
        .arg("--spec")
        .arg(&spec_path)
        .arg("--out")
        .arg(&out_path)
        .env("CHROME_BIN", &fake_chrome)
        .output()
        .expect("invoke chrome-devtools-mcp adapter at real launch boundary");

    let captured_raw = std::fs::read_to_string(&capture_path).unwrap_or_else(|err| {
        panic!("fake chrome-devtools-mcp shim was not invoked at launch boundary ({err})")
    });
    let captured: serde_json::Value =
        serde_json::from_str(&captured_raw).expect("parse captured launch JSON");
    let args: Vec<String> = captured["argv"]
        .as_array()
        .expect("captured argv array")
        .iter()
        .map(|v| v.as_str().expect("argv string").to_owned())
        .collect();
    assert!(
        args.iter().any(|arg| arg == "--no-performance-crux"),
        "chrome-devtools-mcp MUST pass --no-performance-crux, got {args:?}"
    );
    assert!(
        args.iter().any(|arg| arg == "--no-usage-statistics"),
        "chrome-devtools-mcp MUST pass --no-usage-statistics, got {args:?}"
    );
    assert_eq!(
        captured["noUsageEnv"].as_str(),
        Some("1"),
        "chrome-devtools-mcp MUST set CHROME_DEVTOOLS_MCP_NO_USAGE_STATISTICS=1"
    );
}

#[test]
fn workspace_lockfiles_contain_no_late_2026_competitor_packages() {
    let root = workspace_root();
    let uv_lock = std::fs::read_to_string(root.join("uv.lock")).expect("read workspace uv.lock");
    for forbidden in [
        "name = \"scrapling\"",
        "name = \"crawl4ai\"",
        "name = \"browser-use\"",
        "name = \"patchright\"",
        "name = \"camoufox\"",
    ] {
        assert!(
            !uv_lock.contains(forbidden),
            "workspace uv.lock must not contain competitor package `{forbidden}`"
        );
    }
    let pnpm_lock = std::fs::read_to_string(root.join("pnpm-lock.yaml"))
        .expect("read workspace pnpm-lock.yaml");
    for forbidden in [
        "agent-browser@",
        "@playwright/mcp@",
        "@playwright/cli@",
        "chrome-devtools-mcp@",
    ] {
        assert!(
            !pnpm_lock.contains(forbidden),
            "workspace pnpm-lock.yaml must not contain competitor package `{forbidden}`"
        );
    }
    let cargo_lock =
        std::fs::read_to_string(root.join("Cargo.lock")).expect("read workspace Cargo.lock");
    for forbidden in [
        "name = \"lightpanda\"",
        "name = \"firecrawl\"",
        "name = \"webclaw\"",
    ] {
        assert!(
            !cargo_lock.contains(forbidden),
            "workspace Cargo.lock must not contain competitor package `{forbidden}`"
        );
    }
}

#[rstest]
#[case::agent_browser("agent-browser", &["node", "pnpm"])]
#[case::playwright_mcp("playwright-mcp", &["node", "pnpm"])]
#[case::playwright_cli("playwright-cli", &["node", "pnpm"])]
#[case::chrome_devtools_mcp("chrome-devtools-mcp", &["node", "pnpm"])]
#[case::browser_use("browser-use", &["uv"])]
#[case::patchright("patchright", &["uv"])]
#[case::camoufox("camoufox", &["uv"])]
fn late_2026_browser_agent_mcp_competitor_passes_live_validate_against_proving_ground(
    #[case] competitor: &str,
    #[case] required_bins: &[&str],
) {
    let missing_bins: Vec<&str> = required_bins
        .iter()
        .copied()
        .filter(|bin| resolve_executable_on_path(bin).is_none())
        .collect();
    if !missing_bins.is_empty() {
        crate::skip_or_fail_missing_tool(
            &format!("late-2026 competitor `{competitor}` validation"),
            &format!("missing required executables {missing_bins:?} on PATH"),
        );
        return;
    }

    let root = workspace_root();
    let dir = root.join("goodfetch-bench/competitors").join(competitor);
    let loaded = load_competitor_dir(&dir, &root)
        .unwrap_or_else(|err| panic!("competitor `{competitor}` manifest invalid: {err}"));
    let supported_scenarios = loaded
        .manifest
        .scenarios
        .values()
        .filter(|cap| cap.supported)
        .count();
    let expected_checks = supported_scenarios * loaded.manifest.lifecycles.len();

    for guarantee_axis in [GuaranteeAxis::Matched, GuaranteeAxis::Default] {
        let mut req = ValidateRequest::for_target(competitor);
        req.explicit_dir = Some(dir.clone());
        req.workspace_root = Some(root.clone());
        req.smoke_pages = 5;
        req.guarantee_axis = guarantee_axis;
        req.build_timeout = Duration::from_secs(600);
        req.trial_timeout = Duration::from_secs(90);

        let report = validate_competitor(&req).unwrap_or_else(|err| {
            panic!("validate infrastructure error for `{competitor}` ({guarantee_axis:?}): {err}")
        });
        assert!(
            report.manifest_ok,
            "competitor `{competitor}` manifest check failed: {:?}",
            report.violations
        );
        assert!(
            report.build_ok,
            "competitor `{competitor}` build failed: {:?}",
            report.violations
        );
        assert!(
            report.passed,
            "competitor `{competitor}` ({guarantee_axis:?}) failed validate:\nviolations={:?}\nscenarios={:#?}",
            report.violations, report.scenarios
        );
        assert_eq!(
            report.scenarios.len(),
            expected_checks,
            "expected {expected_checks} (supported scenarios x lifecycles) checks for `{competitor}`"
        );
        for sc in &report.scenarios {
            assert!(
                sc.same_work_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) same_work failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.oracle_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) oracle failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.guarantees_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) guarantees failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert_eq!(
                sc.surviving_children, 0,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) left orphans",
                sc.scenario, sc.lifecycle
            );
        }
    }
}

#[rstest]
#[case::scrapling("scrapling", &["uv"])]
#[case::crawl4ai("crawl4ai", &["uv"])]
#[case::colly("colly", &["go"])]
fn late_2026_crawl_competitor_passes_live_validate_against_proving_ground(
    #[case] competitor: &str,
    #[case] required_bins: &[&str],
) {
    let missing_bins: Vec<&str> = required_bins
        .iter()
        .copied()
        .filter(|bin| resolve_executable_on_path(bin).is_none())
        .collect();
    if !missing_bins.is_empty() {
        crate::skip_or_fail_missing_tool(
            &format!("late-2026 competitor `{competitor}` validation"),
            &format!("missing required executables {missing_bins:?} on PATH"),
        );
        return;
    }

    let root = workspace_root();
    let dir = root.join("goodfetch-bench/competitors").join(competitor);
    let loaded = load_competitor_dir(&dir, &root)
        .unwrap_or_else(|err| panic!("competitor `{competitor}` manifest invalid: {err}"));
    let supported_scenarios = loaded
        .manifest
        .scenarios
        .values()
        .filter(|cap| cap.supported)
        .count();
    let expected_checks = supported_scenarios * loaded.manifest.lifecycles.len();

    for guarantee_axis in [GuaranteeAxis::Matched, GuaranteeAxis::Default] {
        let mut req = ValidateRequest::for_target(competitor);
        req.explicit_dir = Some(dir.clone());
        req.workspace_root = Some(root.clone());
        req.smoke_pages = 5;
        req.guarantee_axis = guarantee_axis;
        req.build_timeout = Duration::from_secs(600);
        req.trial_timeout = Duration::from_secs(60);

        let report = validate_competitor(&req).unwrap_or_else(|err| {
            panic!("validate infrastructure error for `{competitor}` ({guarantee_axis:?}): {err}")
        });
        assert!(
            report.manifest_ok,
            "competitor `{competitor}` manifest check failed: {:?}",
            report.violations
        );
        assert!(
            report.build_ok,
            "competitor `{competitor}` build failed: {:?}",
            report.violations
        );
        assert!(
            report.passed,
            "competitor `{competitor}` ({guarantee_axis:?}) failed validate:\nviolations={:?}\nscenarios={:#?}",
            report.violations, report.scenarios
        );
        assert_eq!(
            report.scenarios.len(),
            expected_checks,
            "expected {expected_checks} (supported scenarios x lifecycles) checks for `{competitor}`"
        );
        for sc in &report.scenarios {
            assert!(
                sc.same_work_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) same_work failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.oracle_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) oracle failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.guarantees_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) guarantees failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert_eq!(
                sc.surviving_children, 0,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) left orphans",
                sc.scenario, sc.lifecycle
            );
        }
    }
}
