//! Integration tests for `#4175`: `--tier core` competitor catalog, manifest
//! validation, Spider allocator promotion (`RowClass::Main`), license isolation
//! (zero AGPL/GPL linked into Foxhound/Collie), and live Proving ground
//! validation.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use goodfetch_bench::competitor::{
    CompetitorTier, RowClass, discover_competitors, load_competitor_dir, resolve_executable_on_path,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use rstest::rstest;

fn has_cached_chromium() -> bool {
    for env_key in ["CHROME_BIN", "GOODFETCH_CHROME_BIN"] {
        if let Some(val) = std::env::var_os(env_key)
            && Path::new(&val).is_file()
        {
            return true;
        }
    }
    let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) else {
        return false;
    };
    let home = PathBuf::from(home);
    let roots = [
        home.join(".cache/goodfetch/chrome-for-testing"),
        home.join(".cache/puppeteer/chrome-headless-shell"),
        home.join(".cache/puppeteer/chrome"),
        home.join(".cache/ms-playwright"),
    ];
    let candidate_names: &[&str] = if cfg!(windows) {
        &["chrome.exe", "chrome-headless-shell.exe"]
    } else {
        &["chrome", "chrome-headless-shell", "Chromium"]
    };
    let mut stack: Vec<PathBuf> = roots.into_iter().filter(|p| p.is_dir()).collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| candidate_names.contains(&name))
            {
                return true;
            }
        }
    }
    false
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("goodfetch-bench lives under workspace root")
        .to_path_buf()
}

#[test]
fn all_eight_core_competitors_discover_and_validate_manifests() {
    let root = workspace_root();
    let competitors_dir = root.join("goodfetch-bench/competitors");
    let loaded: Vec<_> = discover_competitors(&competitors_dir, &root)
        .expect("discover competitors")
        .into_iter()
        .filter(|c| c.manifest.tier == CompetitorTier::Core)
        .collect();

    let names: BTreeSet<&str> = loaded.iter().map(|c| c.manifest.name.as_str()).collect();
    let expected: BTreeSet<&str> = [
        "foxhound",
        "collie",
        "spider",
        "crawlee-js",
        "crawlee-py",
        "scrapy",
        "playwright",
        "puppeteer-stagehand",
    ]
    .into_iter()
    .collect();
    assert_eq!(names, expected, "exact 8 --tier core competitors required");

    for comp in &loaded {
        assert_eq!(comp.manifest.tier, CompetitorTier::Core);
        // External competitors must ship a real lockfile on disk inside their dir.
        if !matches!(comp.manifest.name.as_str(), "foxhound" | "collie") {
            let lock_path = comp.dir.join(&comp.manifest.lockfile);
            assert!(
                lock_path.is_file(),
                "competitor `{}` lockfile missing at {}",
                comp.manifest.name,
                lock_path.display()
            );
        }
    }

    // Spider README allocators (jemalloc + mimalloc) must be promoted to RowClass::Main
    // under Peak (spec #4144, ticket #4175).
    let spider = load_competitor_dir(&competitors_dir.join("spider"), &root).expect("load spider");
    let peak_default = spider
        .manifest
        .profiles
        .peak_default
        .as_ref()
        .expect("spider peak_default");
    assert_eq!(peak_default.allocator, "jemalloc");
    assert_eq!(peak_default.row_class, RowClass::Main);

    let peak_matched = &spider.manifest.profiles.peak_matched;
    assert_eq!(peak_matched.allocator, "mimalloc");
    assert_eq!(peak_matched.row_class, RowClass::Main);

    let base_matched = &spider.manifest.profiles.base_matched;
    assert_eq!(base_matched.allocator, "system");
    assert_eq!(base_matched.row_class, RowClass::Main);

    // Spider allocator profiles must resolve to distinct target directories so
    // building system, jemalloc, and mimalloc never overwrites one another (F11).
    let os = goodfetch_bench::competitor::TargetOs::current();
    let sys_cmd = spider.manifest.run_cmd.resolve_argv_with_allocator(
        os,
        &spider.dir,
        &root,
        &base_matched.allocator,
    );
    let je_cmd = spider.manifest.run_cmd.resolve_argv_with_allocator(
        os,
        &spider.dir,
        &root,
        &peak_default.allocator,
    );
    let mi_cmd = spider.manifest.run_cmd.resolve_argv_with_allocator(
        os,
        &spider.dir,
        &root,
        &peak_matched.allocator,
    );
    assert_ne!(sys_cmd, je_cmd);
    assert_ne!(sys_cmd, mi_cmd);
    assert_ne!(je_cmd, mi_cmd);
}

#[test]
fn spider_and_external_competitors_stay_isolated_from_product_dependency_graph() {
    let root = workspace_root();
    let out = goodfetch_test_support::child_cargo::command("cargo")
        .args(["metadata", "--format-version", "1", "--locked", "--offline"])
        .current_dir(&root)
        .output()
        .expect("cargo metadata");
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse cargo metadata");
    let packages = meta["packages"]
        .as_array()
        .expect("packages array in cargo metadata");

    // Spider competitor crate must remain outside the workspace so its dependency
    // graph never leaks into Collie or Foxhound.
    let spider_in_workspace = packages.iter().any(|pkg| {
        pkg.get("name").and_then(serde_json::Value::as_str) == Some("goodfetch-compare-spider")
    });
    assert!(
        !spider_in_workspace,
        "goodfetch-compare-spider must stand outside the workspace"
    );

    // Ensure zero AGPL or GPL packages are present in the workspace dependency graph.
    for pkg in packages {
        let name = pkg["name"].as_str().unwrap_or("");
        let license = pkg["license"].as_str().unwrap_or("");
        let upper = license.to_ascii_uppercase();
        let has_copyleft_only = (upper.contains("AGPL") || upper.contains("GPL"))
            && !upper.contains("MIT")
            && !upper.contains("APACHE")
            && !upper.contains("BSD")
            && !upper.contains("MPL")
            && !upper.contains("ISC");
        assert!(
            !has_copyleft_only,
            "copyleft-only crate `{name}` (`{license}`) must not enter workspace dependency graph"
        );
    }
}

fn require_all_scaffolds() -> bool {
    std::env::var("GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

#[rstest]
#[case::spider("spider", &["cargo"], false)]
#[case::crawlee_js("crawlee-js", &["node", "pnpm"], false)]
#[case::crawlee_py("crawlee-py", &["uv"], false)]
#[case::scrapy("scrapy", &["uv"], true)]
#[case::playwright("playwright", &["node", "pnpm"], true)]
#[case::puppeteer_stagehand("puppeteer-stagehand", &["node", "pnpm"], true)]
fn core_competitor_passes_live_validate_against_proving_ground(
    #[case] competitor: &str,
    #[case] required_bins: &[&str],
    #[case] needs_browser: bool,
) {
    let missing_bins: Vec<&str> = required_bins
        .iter()
        .copied()
        .filter(|bin| resolve_executable_on_path(bin).is_none())
        .collect();
    if !missing_bins.is_empty() {
        assert!(
            !require_all_scaffolds(),
            "GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1: missing required executables {missing_bins:?} for core competitor `{competitor}`"
        );
        tracing::warn!(
            competitor,
            missing_bins = ?missing_bins,
            "skipping core competitor validation: required executables not found on PATH (set GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1 to fail closed)"
        );
        return;
    }
    if needs_browser && !has_cached_chromium() {
        assert!(
            !require_all_scaffolds(),
            "GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1: cached Chromium required for core competitor `{competitor}` was not found"
        );
        tracing::warn!(
            competitor,
            "skipping core competitor validation: no cached Chromium found (set GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1 to fail closed)"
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

    let mut req = ValidateRequest::for_target(competitor);
    req.explicit_dir = Some(dir);
    req.workspace_root = Some(root);
    req.smoke_pages = 5;
    req.build_timeout = std::time::Duration::from_secs(600);

    let report = validate_competitor(&req)
        .unwrap_or_else(|err| panic!("validate infrastructure error for `{competitor}`: {err}"));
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
        "competitor `{competitor}` failed validate:\nviolations={:?}\nscenarios={:#?}",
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
            "{competitor}/{}/{:?} same_work failed: {:?}",
            sc.scenario, sc.lifecycle, sc.violations
        );
        assert!(
            sc.oracle_ok,
            "{competitor}/{}/{:?} oracle failed: {:?}",
            sc.scenario, sc.lifecycle, sc.violations
        );
        assert!(
            sc.guarantees_ok,
            "{competitor}/{}/{:?} guarantees failed: {:?}",
            sc.scenario, sc.lifecycle, sc.violations
        );
        assert_eq!(
            sc.surviving_children, 0,
            "{competitor}/{}/{:?} left surviving child processes",
            sc.scenario, sc.lifecycle
        );
    }
}
