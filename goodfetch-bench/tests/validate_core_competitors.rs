//! Integration tests for `#4175`: `--tier core` competitor catalog, manifest
//! validation, Spider allocator promotion (`RowClass::Main`), license isolation
//! (zero AGPL/GPL linked into Foxhound/Collie), and live Proving ground
//! validation.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests read manifests, inspect cargo metadata, and run competitor validation"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use goodfetch_bench::competitor::{
    CompetitorTier, RowClass, discover_competitors, load_competitor_dir,
};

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
