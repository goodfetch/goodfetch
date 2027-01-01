//! Integration tests for `#4175`: `--tier core` competitor catalog, manifest
//! validation, Spider allocator promotion (`RowClass::Main`), license isolation
//! (zero AGPL/GPL linked into Foxhound/Collie), and live Proving ground
//! validation.

mod actions;
mod agpl_containers;
mod late_2026;
mod w8_antibot;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use goodfetch_bench::competitor::{
    CompetitorManifest, CompetitorTier, LoadedCompetitor, OsCommand, RowClass,
    discover_competitors, load_competitor_dir, resolve_executable_on_path,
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

/// Covers: story:2-20
#[test]
fn python_build_and_run_use_the_same_isolated_project_interpreter() {
    use goodfetch_bench::competitor::{Ecosystem, TargetOs};
    let root = workspace_root();
    let mut environments = BTreeSet::new();
    for comp in discover_competitors(&root.join("goodfetch-bench/competitors"), &root).unwrap() {
        if comp.manifest.ecosystem != Ecosystem::Python {
            continue;
        }
        let expected = comp.dir.join(".venv");
        for command in [&comp.manifest.build_cmd, &comp.manifest.run_cmd] {
            let env = command.resolve_env(TargetOs::current(), &comp.dir, &root);
            assert_eq!(
                env.get("UV_PROJECT_ENVIRONMENT").map(Path::new),
                Some(expected.as_path()),
                "{} must not inherit another project's environment",
                comp.manifest.name,
            );
        }
        assert!(environments.insert(expected));
    }
    assert_eq!(environments.len(), 7);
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

    // Spider separates build/allocator selection from guarantee selection (#4790):
    // Peak x Default and Peak x Matched share identical build settings, while
    // system, jemalloc, and mimalloc are declared as RowClass::Main build variants
    // under identical guarantees with workload-preselected documented primary.
    let spider = load_competitor_dir(&competitors_dir.join("spider"), &root).expect("load spider");
    let peak_default = spider
        .manifest
        .profiles
        .peak_default
        .as_ref()
        .expect("spider peak_default");
    let peak_matched = &spider.manifest.profiles.peak_matched;
    assert_eq!(peak_default.allocator, peak_matched.allocator);
    assert_eq!(peak_default.row_class, RowClass::Main);
    assert_eq!(peak_matched.row_class, RowClass::Main);

    let base_matched = &spider.manifest.profiles.base_matched;
    assert_eq!(base_matched.allocator, "system");
    assert_eq!(base_matched.row_class, RowClass::Main);

    let variant_allocators: Vec<&str> = spider
        .manifest
        .build_variants
        .iter()
        .map(|v| v.allocator.as_str())
        .collect();
    assert_eq!(variant_allocators, vec!["system", "jemalloc", "mimalloc"]);
    assert!(
        spider
            .manifest
            .build_variants
            .iter()
            .all(|v| v.row_class == RowClass::Main)
    );
    assert_eq!(
        spider.manifest.documented_primary_allocator("raw"),
        Some("jemalloc")
    );
    assert_eq!(
        spider.manifest.documented_primary_allocator("handled"),
        Some("mimalloc")
    );

    // Spider allocator profiles must resolve to distinct target directories so
    // building system, jemalloc, and mimalloc never overwrites one another (F11).
    let os = goodfetch_bench::competitor::TargetOs::current();
    let sys_cmd =
        spider
            .manifest
            .run_cmd
            .resolve_argv_with_allocator(os, &spider.dir, &root, "system");
    let je_cmd =
        spider
            .manifest
            .run_cmd
            .resolve_argv_with_allocator(os, &spider.dir, &root, "jemalloc");
    let mi_cmd =
        spider
            .manifest
            .run_cmd
            .resolve_argv_with_allocator(os, &spider.dir, &root, "mimalloc");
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

/// Derives a smoke-validation overlay manifest for `spider` (`#4485`) that builds
/// the real `goodfetch-bench/competitors/spider` crate with Cargo's fast
/// `[profile.validate]` profile (`opt-level = 0`, `debug = 0`, `lto = false`,
/// unified host/target build-override) into an isolated `validate/` output
/// subdirectory, while keeping the committed `competitor.toml` on `--release`
/// (`lto = "fat"`, `codegen-units = 1`) for timed `just bench compare` runs.
fn derive_spider_smoke_validate_manifest(loaded: &LoadedCompetitor) -> CompetitorManifest {
    let real_dir = loaded.dir.to_string_lossy().into_owned();
    let mut manifest = loaded.manifest.clone();
    if manifest.lockfile != "stdlib" {
        manifest.lockfile = loaded
            .dir
            .join(&manifest.lockfile)
            .to_string_lossy()
            .into_owned();
    }

    let rewrite_build_argv = |argv: &mut Vec<String>, replaced: &mut bool| {
        let mut out = Vec::with_capacity(argv.len() + 1);
        for token in argv.drain(..) {
            if token == "--release" {
                out.push("--profile".to_owned());
                out.push("validate".to_owned());
                *replaced = true;
            } else {
                out.push(token.replace("{dir}", &real_dir));
            }
        }
        *argv = out;
    };
    let rewrite_run_argv = |argv: &mut Vec<String>, replaced: &mut bool| {
        for token in argv.iter_mut() {
            let expanded = token.replace("{dir}", &real_dir);
            if expanded.contains("/release/") {
                *token = expanded.replace("/release/", "/validate/");
                *replaced = true;
            } else {
                *token = expanded;
            }
        }
    };
    let rewrite_cmd_env_and_cwd = |cmd: &mut OsCommand| {
        cmd.cwd = Some(match &cmd.cwd {
            Some(existing) => existing.replace("{dir}", &real_dir),
            None => real_dir.clone(),
        });
        for val in cmd.env.values_mut() {
            *val = val.replace("{dir}", &real_dir);
        }
    };

    let mut replaced_build_release = false;
    rewrite_build_argv(&mut manifest.build_cmd.default, &mut replaced_build_release);
    if let Some(linux) = manifest.build_cmd.linux.as_mut() {
        rewrite_build_argv(linux, &mut replaced_build_release);
    }
    if let Some(macos) = manifest.build_cmd.macos.as_mut() {
        rewrite_build_argv(macos, &mut replaced_build_release);
    }
    if let Some(windows) = manifest.build_cmd.windows.as_mut() {
        rewrite_build_argv(windows, &mut replaced_build_release);
    }
    rewrite_cmd_env_and_cwd(&mut manifest.build_cmd);
    assert!(
        replaced_build_release,
        "spider competitor.toml build_cmd must keep `--release` for timed benchmarks"
    );

    let mut replaced_run_release = false;
    rewrite_run_argv(&mut manifest.run_cmd.default, &mut replaced_run_release);
    if let Some(linux) = manifest.run_cmd.linux.as_mut() {
        rewrite_run_argv(linux, &mut replaced_run_release);
    }
    if let Some(macos) = manifest.run_cmd.macos.as_mut() {
        rewrite_run_argv(macos, &mut replaced_run_release);
    }
    if let Some(windows) = manifest.run_cmd.windows.as_mut() {
        rewrite_run_argv(windows, &mut replaced_run_release);
    }
    rewrite_cmd_env_and_cwd(&mut manifest.run_cmd);
    assert!(
        replaced_run_release,
        "spider competitor.toml run_cmd must keep `/release/` for timed benchmarks"
    );

    manifest
}

fn stage_spider_smoke_validate_dir(loaded: &LoadedCompetitor) -> tempfile::TempDir {
    let manifest = derive_spider_smoke_validate_manifest(loaded);
    let tmp = tempfile::TempDir::new().expect("create spider smoke validate overlay dir");
    let encoded = toml::to_string(&manifest).expect("serialize spider smoke validate manifest");
    std::fs::write(tmp.path().join("competitor.toml"), encoded)
        .expect("write spider smoke validate competitor.toml");
    tmp
}

fn assert_spider_smoke_overlay_manifest(spider_dir: &Path, root: &Path) {
    // Committed competitor.toml keeps `--release` and `/release/` for timed runs,
    // while the smoke overlay switches only the Cargo profile to `validate`.
    let loaded = load_competitor_dir(spider_dir, root).expect("load spider manifest");
    assert!(
        loaded
            .manifest
            .build_cmd
            .default
            .iter()
            .any(|arg| arg == "--release"),
        "committed spider competitor.toml must build `--release`"
    );
    assert!(
        loaded
            .manifest
            .run_cmd
            .default
            .iter()
            .any(|arg| arg.contains("/release/")),
        "committed spider competitor.toml must run `/release/` binary"
    );

    let staged = stage_spider_smoke_validate_dir(&loaded);
    let overlay = load_competitor_dir(staged.path(), root)
        .expect("spider smoke overlay manifest must validate cleanly");
    assert_eq!(overlay.manifest.scenarios, loaded.manifest.scenarios);
    assert_eq!(overlay.manifest.lifecycles, loaded.manifest.lifecycles);
    assert!(
        overlay
            .manifest
            .build_cmd
            .default
            .windows(2)
            .any(|pair| pair == ["--profile", "validate"]),
        "overlay build_cmd must pass `--profile validate`: {:?}",
        overlay.manifest.build_cmd.default
    );
    assert!(
        !overlay
            .manifest
            .build_cmd
            .default
            .iter()
            .any(|arg| arg == "--release"),
        "overlay build_cmd must not pass `--release`: {:?}",
        overlay.manifest.build_cmd.default
    );
    assert!(
        overlay
            .manifest
            .run_cmd
            .default
            .iter()
            .any(|arg| arg.contains("/validate/goodfetch-compare-spider")),
        "overlay run_cmd must target isolated `/validate/` binary: {:?}",
        overlay.manifest.run_cmd.default
    );
}

#[test]
fn spider_release_profile_stays_fully_optimized_while_validate_profile_is_fast() {
    let root = workspace_root();
    let spider_dir = root.join("goodfetch-bench/competitors/spider");
    let cargo_toml_raw =
        std::fs::read_to_string(spider_dir.join("Cargo.toml")).expect("read spider Cargo.toml");
    let cargo_toml: toml::Value = toml::from_str(&cargo_toml_raw).expect("parse spider Cargo.toml");

    // Timed benchmarks (`just bench compare`) MUST keep full release optimization.
    let release = cargo_toml
        .get("profile")
        .and_then(|p| p.get("release"))
        .expect("spider Cargo.toml must define [profile.release]");
    assert_eq!(
        release.get("lto").and_then(toml::Value::as_str),
        Some("fat")
    );
    assert_eq!(
        release
            .get("codegen-units")
            .and_then(toml::Value::as_integer),
        Some(1)
    );
    assert_eq!(
        release.get("opt-level").and_then(toml::Value::as_integer),
        Some(3)
    );

    // Smoke conformance validation (`case_1_spider`, #4485) builds with fast
    // `[profile.validate]` whose host `build-override` matches target settings
    // so Cargo unifies vendored `openssl-sys` into a single `-O0` build.
    let validate = cargo_toml
        .get("profile")
        .and_then(|p| p.get("validate"))
        .expect("spider Cargo.toml must define [profile.validate]");
    assert_eq!(
        validate.get("opt-level").and_then(toml::Value::as_integer),
        Some(0)
    );
    assert_eq!(
        validate.get("debug").and_then(toml::Value::as_integer),
        Some(0)
    );
    assert_eq!(
        validate.get("lto").and_then(toml::Value::as_bool),
        Some(false)
    );
    assert_eq!(
        validate.get("incremental").and_then(toml::Value::as_bool),
        Some(false)
    );
    let build_override = validate
        .get("build-override")
        .expect("spider [profile.validate.build-override] must match target settings");
    assert_eq!(
        build_override
            .get("opt-level")
            .and_then(toml::Value::as_integer),
        Some(0)
    );
    assert_eq!(
        build_override
            .get("debug")
            .and_then(toml::Value::as_integer),
        Some(0)
    );

    assert_spider_smoke_overlay_manifest(&spider_dir, &root);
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
        crate::skip_or_fail_missing_tool(
            &format!("core competitor `{competitor}` validation"),
            &format!("missing required executables {missing_bins:?} on PATH"),
        );
        return;
    }
    if needs_browser && !has_cached_chromium() {
        crate::skip_or_fail_missing_tool(
            &format!("core competitor `{competitor}` validation"),
            "no cached Chromium found",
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

    // Spider builds with `lto = "fat"` + `codegen-units = 1` in `[profile.release]`
    // for timed benchmarks, which took ~190-215s during this 5-page smoke test
    // (#4485). Stage an overlay manifest that builds the exact same locked Spider
    // crate with `[profile.validate]` into an isolated `validate/` directory while
    // leaving committed `competitor.toml` and `[profile.release]` untouched.
    let spider_overlay = (competitor == "spider").then(|| stage_spider_smoke_validate_dir(&loaded));
    let validate_dir = spider_overlay
        .as_ref()
        .map_or(dir, |tmp| tmp.path().to_path_buf());

    let mut req = ValidateRequest::for_target(competitor);
    req.explicit_dir = Some(validate_dir);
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
        let repeated = sc.lifecycle == goodfetch_bench::competitor::LifecycleKind::Warm
            && sc.scenario != "w8-antibot";
        assert_eq!(sc.jobs_checked, if repeated { 2 } else { 1 }, "{sc:#?}");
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

const SYNTHETIC_VALIDATE_ADAPTER_PY: &str = r#"
from __future__ import annotations
import html
import http.client
import json
import os
import re
import sys
from collections import deque
from pathlib import Path
from urllib.parse import urljoin, urlparse

HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)
TITLE_RE = re.compile(r"<title[^>]*>(.*?)</title>", re.IGNORECASE | re.DOTALL)
ARTICLE_RE = re.compile(r"<article[^>]*>(.*?)</article>", re.IGNORECASE | re.DOTALL)
AD_RE = re.compile(r'<div[^>]*class="[^"]*\bad-slot\b[^"]*"[^>]*>.*?</div>', re.S)
TAG_RE = re.compile(r"<[^>]+>")


def fetch_raw(pg_addr: str, raw_url: str, timeout_s: float) -> tuple[int, dict[str, str], str, int]:
    parsed = urlparse(raw_url)
    host, port_str = pg_addr.rsplit(":", 1)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    conn = http.client.HTTPConnection(host, int(port_str), timeout=timeout_s)
    try:
        conn.request("GET", path, headers={"Host": parsed.netloc, "Connection": "close"})
        resp = conn.getresponse()
        body = resp.read()
        headers = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, headers, body.decode("utf-8", errors="replace"), len(body)
    finally:
        conn.close()


def fetch_following(pg_addr: str, raw_url: str, timeout_s: float) -> tuple[str, int, str, int]:
    current = raw_url
    for _ in range(5):
        status, headers, body, size = fetch_raw(pg_addr, current, timeout_s)
        if status in (301, 302, 303, 307, 308) and "location" in headers:
            current = urljoin(current, headers["location"])
            continue
        return current, status, body, size
    return current, 0, "", 0


def clean_text(raw: str) -> str:
    return " ".join(html.unescape(raw).split())


def extract_title(body: str) -> str:
    m = TITLE_RE.search(body)
    return clean_text(m.group(1)) if m else ""


def extract_article_body(body: str) -> str:
    m = ARTICLE_RE.search(body)
    fragment = AD_RE.sub("", m.group(1)) if m else body
    return clean_text(TAG_RE.sub(" ", fragment))


def extract_handled_fields(body: str) -> dict[str, str | None]:
    fields: dict[str, str | None] = {
        "title": extract_title(body) or None,
        "name": None,
        "id": None,
        "home": None,
        "home_label": None,
        "header": None,
        "nav": None,
        "footer": None,
        "first_child": None,
        "first_child_name": None,
        "second_child": None,
        "second_child_name": None,
    }
    for k in range(1, 9):
        fields[f"paragraph_{k}"] = None

    m_id = re.search(r'<article[^>]*class="[^"]*\bitem\b[^"]*"[^>]*data-id="([^"]+)"', body)
    if m_id:
        fields["id"] = clean_text(m_id.group(1))
    m_name = re.search(r'<h1[^>]*class="[^"]*\bname\b[^"]*"[^>]*>(.*?)</h1>', body, re.S)
    if m_name:
        fields["name"] = clean_text(TAG_RE.sub(" ", m_name.group(1)))
    m_header = re.search(r"<header[^>]*>.*?<p[^>]*>(.*?)</p>.*?</header>", body, re.S)
    if m_header:
        fields["header"] = clean_text(TAG_RE.sub(" ", m_header.group(1)))
    m_nav = re.search(r"<nav[^>]*>(.*?)</nav>", body, re.S)
    if m_nav:
        nav_html = m_nav.group(1)
        m_nav_p = re.search(r"<p[^>]*>(.*?)</p>", nav_html, re.S)
        if m_nav_p:
            fields["nav"] = clean_text(TAG_RE.sub(" ", m_nav_p.group(1)))
        m_home = re.search(r'<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>', nav_html, re.S)
        if m_home:
            fields["home"] = clean_text(m_home.group(1))
            fields["home_label"] = clean_text(TAG_RE.sub(" ", m_home.group(2)))
        m_ul = re.search(r'<ul[^>]*class="[^"]*\bpages\b[^"]*"[^>]*>(.*?)</ul>', nav_html, re.S)
        if m_ul:
            children = re.findall(r'<li[^>]*>\s*<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>\s*</li>', m_ul.group(1), re.S)
            for idx, prefix in ((0, "first_child"), (1, "second_child")):
                if idx < len(children):
                    fields[prefix] = clean_text(children[idx][0])
                    fields[f"{prefix}_name"] = clean_text(TAG_RE.sub(" ", children[idx][1]))
    m_footer = re.search(r"<footer[^>]*>.*?<p[^>]*>(.*?)</p>.*?</footer>", body, re.S)
    if m_footer:
        fields["footer"] = clean_text(TAG_RE.sub(" ", m_footer.group(1)))
    m_art = ARTICLE_RE.search(body)
    if m_art:
        art_no_ad = AD_RE.sub("", m_art.group(1))
        paras = re.findall(r"<p[^>]*>(.*?)</p>", art_no_ad, re.S)
        for idx, p_html in enumerate(paras[:8], start=1):
            fields[f"paragraph_{idx}"] = clean_text(TAG_RE.sub(" ", p_html))
    return fields


def crawl_bfs(pg_addr: str, seed_url: str, target_pages: int, timeout_s: float, mode: str) -> list[dict]:
    queue: deque[str] = deque([seed_url])
    visited: set[str] = set()
    items: list[dict] = []
    seen_final: set[str] = set()
    while queue and len(items) < target_pages:
        url = queue.popleft()
        if url in visited:
            continue
        visited.add(url)
        final_url, status, body, size = fetch_following(pg_addr, url, timeout_s)
        if status == 200 and final_url not in seen_final:
            seen_final.add(final_url)
            item: dict = {"url": final_url, "status": status, "bytes": size}
            if mode == "extraction-title-only":
                title = extract_title(body)
                item["title"] = title
                item["main_text"] = title
                item["format"] = "text"
            elif mode == "extraction-full-body":
                item["title"] = extract_title(body)
                item["main_text"] = extract_article_body(body)
                item["format"] = "text"
            elif mode in ("handled-clean", "handled-with-404", "handled-false-success", "handled-browser-launch", "handled-altered-field"):
                fields = extract_handled_fields(body)
                if mode == "handled-altered-field" and len(items) == 0:
                    fields["paragraph_2"] = "altered value"
                item["title"] = fields.get("title")
                item["format"] = "fields"
                item["fields"] = fields
            items.append(item)
            for href in HREF_RE.findall(body):
                nxt = urljoin(final_url, href)
                if nxt not in visited:
                    queue.append(nxt)
    return items


def main() -> int:
    args = sys.argv[1:]
    spec_path = args[args.index("--spec") + 1]
    out_path = args[args.index("--out") + 1]
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    mode = os.environ["GF_TEST_ADAPTER_MODE"]
    if mode == "raw-clean":
        assert "dns_server" not in spec["extra"]
        assert spec["extra"]["fixture_dns_verified"] is True
    pg_addr = str(spec["proving_ground_addr"])
    seed_url = str(spec["seed_url"])
    target_pages = max(1, int(spec.get("expected_pages", 1)))
    timeout_s = max(1.0, float(spec.get("timeout_ms", 30000)) / 1000.0)
    parsed_seed = urlparse(seed_url)

    browser_launched = False
    if mode == "raw-with-robots":
        fetch_raw(pg_addr, f"{parsed_seed.scheme}://{parsed_seed.netloc}/robots.txt", timeout_s)
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        pages_fetched = len(items)
    elif mode == "realistic-bypass-redirects":
        items = []
        for idx in range(1, target_pages + 1):
            direct_url = f"{parsed_seed.scheme}://{parsed_seed.netloc}/sites/{target_pages}/{idx}"
            _, status, _, size = fetch_raw(pg_addr, direct_url, timeout_s)
            if status == 200:
                items.append({"url": direct_url, "status": status, "bytes": size})
        pages_fetched = len(items)
    elif mode == "handled-with-404":
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        fetch_raw(pg_addr, f"{parsed_seed.scheme}://{parsed_seed.netloc}/sites/{target_pages}/999", timeout_s)
        pages_fetched = len(items)
    elif mode == "handled-false-success":
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        pages_fetched = len(items) + 1
    elif mode == "handled-browser-launch":
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        pages_fetched = len(items)
        browser_launched = True
    elif mode in ("auto-adaptive", "auto-no-browser"):
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        for item in items[: min(3, len(items))]:
            fetch_following(pg_addr, item["url"], timeout_s)
        pages_fetched = len(items)
        browser_launched = mode == "auto-adaptive"
    elif mode == "auto-single-pass":
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        pages_fetched = len(items)
        browser_launched = True
    else:
        items = crawl_bfs(pg_addr, seed_url, target_pages, timeout_s, mode)
        pages_fetched = len(items)

    out = {
        "ok": pages_fetched >= target_pages,
        "error": None if pages_fetched >= target_pages else f"fetched {pages_fetched}/{target_pages}",
        "pages_fetched": pages_fetched,
        "items": items,
        "browser_launched": browser_launched,
        "elapsed_ms": 1.0,
    }
    if mode.startswith("handled-"):
        out["handler_calls"] = sum("fields" in item for item in items)
    if spec["scenario"] in {"raw", "realistic", "handled", "extraction"}:
        out["http_client"] = {
            "page_attempts": None,
            "budget_rejections": None,
            "settings": {
                "worker_limit": 1,
                "page_budget": None,
                "request_timeout_ms": round(timeout_s * 1000),
                "retry_limit": 0,
                "transport_retry_limit": None,
                "client_scope": "request",
                "policy_scope": "disabled",
                "document_cache": "bypassed",
            },
        }
    Path(out_path).write_text(json.dumps(out), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
"#;

fn run_synthetic_validate(
    scenario: &str,
    guarantees: &[&str],
    mode: &str,
    smoke_pages: u64,
) -> Option<goodfetch_bench::validate::ValidateReport> {
    let (_tmp, req) = synthetic_target(scenario, guarantees, mode, smoke_pages)?;
    Some(
        validate_competitor(&req)
            .unwrap_or_else(|err| panic!("validate infrastructure error for `{mode}`: {err}")),
    )
}

fn synthetic_target(
    scenario: &str,
    guarantees: &[&str],
    mode: &str,
    smoke_pages: u64,
) -> Option<(tempfile::TempDir, ValidateRequest)> {
    let python_bin = if cfg!(windows) { "python" } else { "python3" };
    if resolve_executable_on_path(python_bin).is_none() {
        crate::skip_or_fail_missing_tool(
            &format!("synthetic validate `{scenario}` (`{mode}`)"),
            &format!("required executable `{python_bin}` not found on PATH"),
        );
        return None;
    }

    let tmp = tempfile::TempDir::new().expect("create synthetic competitor dir");
    std::fs::write(tmp.path().join("adapter.py"), SYNTHETIC_VALIDATE_ADAPTER_PY)
        .expect("write synthetic adapter.py");
    let guarantees_toml = guarantees
        .iter()
        .map(|g| format!("\"{g}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let manifest = format!(
        r#"name = "synthetic-{scenario}"
display_name = "Synthetic {scenario}"
ecosystem = "python"
tier = "scaffold"
version = "1.0.0"
lockfile = "stdlib"
license = "MIT OR Apache-2.0"
lifecycles = ["cold"]

[build_cmd]
default = []

[run_cmd]
default = ["python3", "{{dir}}/adapter.py"]
windows = ["python", "{{dir}}/adapter.py"]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false
env = {{ GF_TEST_ADAPTER_MODE = "{mode}" }}

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false
env = {{ GF_TEST_ADAPTER_MODE = "{mode}" }}

[scenarios.{scenario}]
supported = true
max_concurrency = 1
guarantees = [{guarantees_toml}]
"#
    );
    std::fs::write(tmp.path().join("competitor.toml"), manifest)
        .expect("write synthetic competitor.toml");

    let mut req = ValidateRequest::for_target(format!("synthetic-{scenario}"));
    req.explicit_dir = Some(tmp.path().to_path_buf());
    req.workspace_root = Some(workspace_root());
    req.smoke_pages = smoke_pages;
    req.scenario_filter = Some(scenario.to_owned());
    Some((tmp, req))
}

#[test]
fn validation_exercises_and_identifies_every_peak_allocator() {
    let Some((tmp, mut req)) = synthetic_target("raw", &["no-browser-on-http"], "raw-clean", 5)
    else {
        return;
    };
    let path = tmp.path().join("competitor.toml");
    let mut manifest = std::fs::read_to_string(&path).unwrap();
    manifest.push_str(
        r#"
[[build_variants]]
allocator = "system"
compile_axis = "base"
row_class = "main"

[[build_variants]]
allocator = "jemalloc"
compile_axis = "peak"
row_class = "main"

[[build_variants]]
allocator = "mimalloc"
compile_axis = "peak"
row_class = "main"

[primary_allocator_by_workload]
raw = "mimalloc"
"#,
    );
    std::fs::write(path, manifest).unwrap();
    req.compile_axis = goodfetch_bench::competitor::CompileAxis::Peak;
    let report = validate_competitor(&req).unwrap();
    assert!(report.passed, "{report:#?}");
    let json = serde_json::to_value(report).unwrap();
    let cells = json["scenarios"].as_array().unwrap();
    assert_eq!(cells.len(), 2);
    assert_eq!(cells[0]["allocator"], "jemalloc");
    assert_eq!(cells[0]["primary_allocator"], false);
    assert_eq!(cells[1]["allocator"], "mimalloc");
    assert_eq!(cells[1]["primary_allocator"], true);
    for cell in cells {
        assert_eq!(cell["jobs"][0]["traffic"]["case_requests"], 5);
    }
}

#[test]
fn validate_extraction_rejects_title_only_and_accepts_full_proving_ground_body() {
    let Some(title_only) = run_synthetic_validate(
        "extraction",
        &["no-browser-on-http", "extracts-main-content"],
        "extraction-title-only",
        3,
    ) else {
        return;
    };
    assert!(title_only.manifest_ok && title_only.build_ok);
    assert!(
        !title_only.passed,
        "title-only extraction must fail live Proving ground validate: {:#?}",
        title_only.scenarios
    );
    let sc = &title_only.scenarios[0];
    assert_eq!(sc.adapter_pages, sc.observed_pages);
    assert!(!sc.same_work_ok && !sc.oracle_ok);
    assert!(!sc.guarantees_ok);
    assert!(
        sc.violations.iter().any(|v| {
            v.contains("content marker failures")
                && v.contains("recall=")
                && v.contains("f1=")
                && !v.contains("format mismatches")
        }),
        "expected full-body recall/F1 violation without format mismatch, got {:?}",
        sc.violations
    );

    let full_body = run_synthetic_validate(
        "extraction",
        &["no-browser-on-http", "extracts-main-content"],
        "extraction-full-body",
        3,
    )
    .expect("python already checked");
    assert!(
        full_body.passed,
        "full-body extraction must pass live Proving ground validate:\nviolations={:?}\nscenarios={:#?}",
        full_body.violations, full_body.scenarios
    );
}

/// Covers: story:2-20
#[test]
fn warm_default_raw_reports_the_policy_seen_before_the_second_job() {
    use goodfetch_bench::competitor::{GuaranteeAxis, LifecycleKind};

    let mut req = ValidateRequest::for_target("foxhound");
    req.workspace_root = Some(workspace_root());
    req.guarantee_axis = GuaranteeAxis::Default;
    req.scenario_filter = Some("raw".to_owned());
    let report = validate_competitor(&req).expect("Foxhound validation");
    assert!(report.passed, "{report:#?}");
    let warm = report
        .scenarios
        .iter()
        .find(|trial| trial.lifecycle == LifecycleKind::Warm)
        .unwrap();
    let [first, second] = warm.jobs.as_slice() else {
        panic!("expected two dispatches in one process");
    };
    let origin = "realistic.localhost";
    let initial = first.traffic.as_ref().unwrap();
    let repeated = second.traffic.as_ref().unwrap();
    assert_eq!(initial.robots_by_host.get(origin), Some(&1));
    assert!(initial.prior_policy_origins.is_empty());
    assert!(repeated.robots_by_host.is_empty());
    // This site returns 404 for robots.txt. A lookup is not a successful policy read.
    assert!(repeated.prior_policy_origins.is_empty());
    assert_eq!(
        serde_json::to_value(repeated).unwrap()["prior_robots_lookups"],
        serde_json::json!([origin])
    );
    assert_eq!(repeated.case_requests, 5);
}

#[test]
fn validate_thousand_page_raw_crawl_preserves_server_milestones_and_redirects() {
    let Some(report) = run_synthetic_validate("raw", &["no-browser-on-http"], "raw-clean", 1_000)
    else {
        return;
    };

    assert!(report.passed, "{:?}", report.scenarios);
    let job = &report.scenarios[0].jobs[0];
    assert_eq!(job.adapter_reported_pages, Some(1_000));
    assert_eq!(job.adapter_items, Some(1_000));
    assert_eq!(job.observed_pages, 1_000);
    let traffic = job.traffic.as_ref().unwrap();
    assert_eq!(traffic.case_requests, 1_100);
    assert!(traffic.first_request_unix_micros.is_some());
    assert!(traffic.steady_span_micros.is_some());
}

#[test]
fn validate_raw_rejects_robots_txt_when_respect_robots_is_false() {
    let Some(raw_ok) = run_synthetic_validate("raw", &["no-browser-on-http"], "raw-clean", 5)
    else {
        return;
    };
    assert!(raw_ok.passed, "clean raw must pass: {:?}", raw_ok.scenarios);
    let report = serde_json::to_value(&raw_ok).unwrap();
    assert_eq!(report["settings"]["requested_concurrency"], 4);
    assert_eq!(report["settings"]["requested_pages"], 5);
    assert_eq!(report["settings"]["compile_axis"], "base");
    assert_eq!(report["settings"]["guarantee_axis"], "matched");
    let job = &report["scenarios"][0]["jobs"][0];
    assert_eq!(job["expected_pages"], 5);
    assert_eq!(job["concurrency"], 1);
    assert_eq!(job["http_client"]["settings"]["worker_limit"], 1);
    assert_eq!(job["fixture_dns_verified"], true);
    assert_eq!(job["traffic"]["total_requests"], 5);
    assert_eq!(job["traffic"]["peak_inflight"], 1);
    let raw_robots =
        run_synthetic_validate("raw", &["no-browser-on-http"], "raw-with-robots", 5).expect("py");
    assert!(!raw_robots.passed);
    assert!(!raw_robots.scenarios[0].same_work_ok);
    assert!(!raw_robots.scenarios[0].oracle_ok);
    assert!(!raw_robots.scenarios[0].guarantees_ok);
    assert!(
        raw_robots.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("/robots.txt")),
        "expected raw /robots.txt violation, got {:?}",
        raw_robots.scenarios[0].violations
    );
}

#[test]
fn validate_realistic_requires_moved_301_redirect_resolution() {
    let Some(realistic_ok) = run_synthetic_validate(
        "realistic",
        &["no-browser-on-http"],
        "realistic-follow-redirects",
        5,
    ) else {
        return;
    };
    assert!(
        realistic_ok.passed,
        "realistic following /moved/7 redirect must pass: {:?}",
        realistic_ok.scenarios
    );
    assert_eq!(
        realistic_ok.scenarios[0].observed_pages, 7,
        "realistic smoke_pages=5 must bump to 7 pages to exercise /moved/7"
    );
    let realistic_bypass = run_synthetic_validate(
        "realistic",
        &["no-browser-on-http"],
        "realistic-bypass-redirects",
        5,
    )
    .expect("py");
    assert!(!realistic_bypass.passed);
    assert_eq!(realistic_bypass.scenarios[0].observed_pages, 7);
    assert!(!realistic_bypass.scenarios[0].same_work_ok);
    assert!(!realistic_bypass.scenarios[0].oracle_ok);
    assert!(!realistic_bypass.scenarios[0].guarantees_ok);
    assert!(
        realistic_bypass.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("301")),
        "expected realistic 301 violation, got {:?}",
        realistic_bypass.scenarios[0].violations
    );
}

#[test]
fn validate_handled_rejects_errors_false_success_and_browser_launch() {
    let Some(handled_ok) =
        run_synthetic_validate("handled", &["no-browser-on-http"], "handled-clean", 5)
    else {
        return;
    };
    assert!(
        handled_ok.passed,
        "clean handled must pass: {:?}",
        handled_ok.scenarios
    );
    let handled_404 =
        run_synthetic_validate("handled", &["no-browser-on-http"], "handled-with-404", 5)
            .expect("py");
    assert!(!handled_404.passed);
    assert!(
        handled_404.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("4xx/5xx")),
        "expected handled 4xx/5xx violation, got {:?}",
        handled_404.scenarios[0].violations
    );
    let handled_false = run_synthetic_validate(
        "handled",
        &["no-browser-on-http"],
        "handled-false-success",
        5,
    )
    .expect("py");
    assert!(!handled_false.passed);
    assert!(
        handled_false.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("false success")),
        "expected handled false-success violation, got {:?}",
        handled_false.scenarios[0].violations
    );
    let handled_browser = run_synthetic_validate(
        "handled",
        &["no-browser-on-http"],
        "handled-browser-launch",
        5,
    )
    .expect("py");
    assert!(!handled_browser.passed);
    assert!(!handled_browser.scenarios[0].guarantees_ok);

    let handled_count_only =
        run_synthetic_validate("handled", &["no-browser-on-http"], "handled-count-only", 5)
            .expect("py");
    assert!(!handled_count_only.passed);
    assert!(
        handled_count_only.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("count-only")),
        "count-only handled adapter must fail: {:?}",
        handled_count_only.scenarios[0].violations
    );

    let handled_altered = run_synthetic_validate(
        "handled",
        &["no-browser-on-http"],
        "handled-altered-field",
        5,
    )
    .expect("py");
    assert!(!handled_altered.passed);
    assert!(!handled_altered.scenarios[0].same_work_ok);
    assert!(!handled_altered.scenarios[0].oracle_ok);
    assert!(
        handled_altered.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("paragraph_2")),
        "altered field value at correct count must fail: {:?}",
        handled_altered.scenarios[0].violations
    );
}

#[test]
fn validate_auto_requires_browser_and_adaptive_sampling() {
    let Some(auto_ok) = run_synthetic_validate("auto", &["no-browser-on-http"], "auto-adaptive", 5)
    else {
        return;
    };
    assert!(
        auto_ok.passed,
        "adaptive auto must pass even if manifest lists no-browser-on-http: {:?}",
        auto_ok.scenarios
    );
    let auto_no_browser =
        run_synthetic_validate("auto", &["no-browser-on-http"], "auto-no-browser", 5).expect("py");
    assert!(!auto_no_browser.passed);
    assert!(
        auto_no_browser.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("adaptive tier sampling")),
        "expected auto browser violation, got {:?}",
        auto_no_browser.scenarios[0].violations
    );
    let auto_single =
        run_synthetic_validate("auto", &["no-browser-on-http"], "auto-single-pass", 5).expect("py");
    assert!(!auto_single.passed);
    assert!(
        auto_single.scenarios[0]
            .violations
            .iter()
            .any(|v| v.contains("total > distinct")),
        "expected auto repeat sampling violation, got {:?}",
        auto_single.scenarios[0].violations
    );
}

fn find_built_tool(ws: &Path, name: &str) -> Option<PathBuf> {
    ["debug", "release"]
        .into_iter()
        .map(|profile| ws.join("target").join(profile).join(name))
        .find(|p| p.is_file())
}

#[test]
fn foxhound_typescript_handled_program_passes_twenty_field_witness_end_to_end() {
    use goodfetch_bench::adapter::AdapterTrialOutput;
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis};
    use goodfetch_bench::first_party::{
        EngineTransportMode, foxhound_settings_for_scenario, run_foxhound_competitor_cli,
    };
    use goodfetch_bench::proving_ground::ProvingGroundHandle;
    use goodfetch_bench::validate::build_smoke_spec;
    use goodfetch_bench::witness::handled::verify_handled_trial;

    let ws = workspace_root();
    let (Some(pg_bin), Some(foxhound_bin)) = (
        find_built_tool(&ws, "goodfetch-proving-ground"),
        find_built_tool(&ws, "goodfetch-foxhound"),
    ) else {
        return;
    };
    if resolve_executable_on_path("node").is_none() {
        return;
    }

    let pg = ProvingGroundHandle::start(4777, Some(&pg_bin)).expect("start Proving ground");
    let expected_pages = 5_u64;
    let mut spec = build_smoke_spec(
        "handled",
        &pg,
        expected_pages,
        CompileAxis::Base,
        GuaranteeAxis::Matched,
        std::time::Duration::from_secs(60),
    );
    spec.concurrency = 2;
    spec.extra.insert(
        "shipped_bin".to_owned(),
        serde_json::Value::String(foxhound_bin.display().to_string()),
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let spec_path = tmp.path().join("spec.json");
    let out_path = tmp.path().join("out.json");
    std::fs::write(&spec_path, serde_json::to_vec(&spec).expect("encode spec"))
        .expect("write spec");

    run_foxhound_competitor_cli(Some(&spec_path), Some(&out_path), false)
        .expect("run real TypeScript handled program via Foxhound adapter");

    let output: AdapterTrialOutput =
        serde_json::from_str(&std::fs::read_to_string(&out_path).expect("read out.json"))
            .expect("decode AdapterTrialOutput");
    assert!(output.ok, "real TS handled crawl must succeed: {output:?}");
    assert_eq!(output.items.len() as u64, expected_pages);
    assert_eq!(output.handler_calls, Some(expected_pages));
    assert_eq!(output.handled_mode.as_deref(), Some("read"));
    assert!(
        !output.browser_launched,
        "Matched handled crawl must stay HTTP-only without launching Chrome"
    );
    let timing = output
        .delivery_timing
        .expect("delivery timing must cover first, last, and close");
    assert!(timing.first_result_ms.is_some());
    assert!(timing.last_consumed_ms.is_some());
    assert!(timing.close_completed_ms > 0.0);

    let obs = pg.observations().expect("read observations");
    let answers: goodfetch_test_support::ArticleAnswers = pg
        .get_json(&format!(
            "{}/{expected_pages}",
            goodfetch_test_support::ROUTES.article_answers
        ))
        .expect("read /article-answers");

    let verdict = verify_handled_trial(
        &spec,
        output.ok,
        output.pages_fetched,
        &output.items,
        Some(&obs),
        Some(&answers),
        output.handler_calls,
    );
    assert!(
        verdict.ok,
        "real TS handled crawl must pass independent 20-field witness: {verdict:?}"
    );
    assert_eq!(verdict.verified_pages, expected_pages);
    assert_eq!(verdict.false_success_count, 0);
    assert_eq!(verdict.missed_visits, Vec::<String>::new());
    assert_eq!(verdict.omitted_callbacks, Vec::<String>::new());

    let default_cfg = foxhound_settings_for_scenario(
        "handled",
        GuaranteeAxis::Default,
        "127.0.0.1",
        &["article.localhost".to_owned()],
        4,
        EngineTransportMode::Attached,
    );
    assert_eq!(default_cfg.fetch_tier, "auto");
    assert_eq!(default_cfg.politeness_sharing, "shared");
}
