//! Integration tests for `#4175`: `--tier core` competitor catalog, manifest
//! validation, Spider allocator promotion (`RowClass::Main`), license isolation
//! (zero AGPL/GPL linked into Foxhound/Collie), and live Proving ground
//! validation.

mod agpl_containers;
mod late_2026;
mod w8_antibot;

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
    fragment = m.group(1) if m else body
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
        art_no_ad = re.sub(r'<div[^>]*class="[^"]*\bad-slot\b[^"]*"[^>]*>.*?</div>', "", m_art.group(1), flags=re.S)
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
            elif mode == "extraction-full-body":
                item["title"] = extract_title(body)
                item["main_text"] = extract_article_body(body)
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
    Some(
        validate_competitor(&req)
            .unwrap_or_else(|err| panic!("validate infrastructure error for `{mode}`: {err}")),
    )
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
    assert!(sc.same_work_ok && sc.oracle_ok);
    assert!(!sc.guarantees_ok);
    assert!(
        sc.violations
            .iter()
            .any(|v| v.contains("main_text body below threshold")),
        "expected full-body threshold violation, got {:?}",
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

#[test]
fn validate_raw_rejects_robots_txt_when_respect_robots_is_false() {
    let Some(raw_ok) = run_synthetic_validate("raw", &["no-browser-on-http"], "raw-clean", 5)
    else {
        return;
    };
    assert!(raw_ok.passed, "clean raw must pass: {:?}", raw_ok.scenarios);
    let raw_robots =
        run_synthetic_validate("raw", &["no-browser-on-http"], "raw-with-robots", 5).expect("py");
    assert!(!raw_robots.passed);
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
    assert!(realistic_bypass.scenarios[0].oracle_ok);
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
