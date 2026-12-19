//! Cost-tier classification completeness check for Rust integration test
//! binaries (`cargo metadata` `kind == "test"`) and non-unit Vitest suites
//! (spec `#4187`, `#4207`; spec `#4339` / N6).
//!
//! Every `cargo metadata` `kind == "test"` target across the workspace — each
//! top-level `mod <name>;` declared in a `tests/<target>/main.rs` binary and
//! every standalone test binary — must belong to exactly one of the four
//! declarative cost tier profiles in `.config/nextest.toml` (`hermetic`,
//! `browser`, `container`, `heavy`), `[profile.hermetic]` must remain disjoint
//! from the `podman-containers` and `browser-fleet` test groups, the three
//! suite profiles (`t2`, `smoke`, `t3`) must be present, every non-unit Vitest
//! test across the workspace must carry exactly one canonical cost tag
//! (`hermetic`, `browser`, `container`, `registry`) registered under
//! `strictTags: true` in `vitest.config.ts`, and every workspace library crate
//! carrying Rust doctests must be listed in `doctest_crates=(...)` in
//! `ci/just/test.just`.
//!
//! Size: one concern, `xtask test-tiers` workspace soundness verification
//! (nextest cost-tier/suite parity, Vitest cost-tag completeness, and scoped
//! `_test-doctests` allowlist verification) together with its unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use toml::{Table, Value};

use crate::check::Finding;
use crate::metadata;
use crate::runners::listing;
use crate::rust_source;

/// Path to nextest's repository configuration, relative to the workspace root.
const NEXTEST_CONFIG: &str = ".config/nextest.toml";

/// Path to Vitest's root configuration, relative to the workspace root.
const VITEST_CONFIG: &str = "vitest.config.ts";

/// Path to the test justfile defining `_test-doctests` and `doctest_crates=(...)`.
const TEST_JUST: &str = "ci/just/test.just";

/// Declarative cost/dependency tier for Rust `tests/it/` integration modules
/// and non-unit Vitest suites.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub(crate) enum CostTier {
    /// Fast in-process or local-loopback integration tests without real
    /// browsers, containers, local registries, or heavy builds/soaks.
    Hermetic,
    /// Integration or component tests launching real Chrome for Testing /
    /// Chromium or Vitest Browser Mode.
    Browser,
    /// Integration tests requiring Docker/Podman containers, external database
    /// or vault emulators, or Toxiproxy.
    Container,
    /// Package install / publish tests spinning up a local Verdaccio registry
    /// and package managers (`*.install.test.ts`).
    Registry,
    /// Heavy Rust suites: `compile_fail` (trybuild), `soak`, `at_scale`,
    /// `lazyfs`, `service_manager`, `source_build`, `tc_netem`, `simulation`,
    /// `online`, `cargo_consumer`, and `xtask` fixture-building tests.
    Heavy,
}

/// Filter expressions printable via `xtask test-tiers --print-filter <kind>`.
///
/// Separate from [`CostTier`] so `xtask test-slice --cost` only accepts real
/// cost tiers (`hermetic`, `browser`, `container`, `registry`, `heavy`) and
/// never accepts `proptest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum PrintFilterKind {
    Hermetic,
    Browser,
    Container,
    Heavy,
    /// Workspace-wide `proptest!`, `prop_state_machine!`, and `proptest_config()`
    /// tests discovered from Rust sources for T3 `swarm-dst-proptest` (H6).
    Proptest,
}

impl CostTier {
    /// Rust `.config/nextest.toml` cost-tier profiles.
    pub(crate) const RUST_TIERS: [Self; 4] =
        [Self::Hermetic, Self::Browser, Self::Container, Self::Heavy];

    /// Canonical Vitest cost tags declared in `vitest.config.ts`.
    pub(crate) const VITEST_TIERS: [Self; 4] = [
        Self::Hermetic,
        Self::Browser,
        Self::Container,
        Self::Registry,
    ];

    /// Heavy Vitest cost tags excluded when running lightweight/hermetic `T2`.
    pub(crate) const VITEST_HEAVY_TIERS: [Self; 3] =
        [Self::Browser, Self::Container, Self::Registry];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Hermetic => "hermetic",
            Self::Browser => "browser",
            Self::Container => "container",
            Self::Registry => "registry",
            Self::Heavy => "heavy",
        }
    }

    pub(crate) const fn is_rust_tier(self) -> bool {
        !matches!(self, Self::Registry)
    }

    /// Computes a native Vitest `--tags-filter` expression for the requested
    /// cost tiers, or `None` when every Vitest tier is selected.
    ///
    /// Unit tests carry no cost tag (implicitly hermetic), while every non-unit
    /// Vitest test carries exactly one of `hermetic`, `browser`, `container`,
    /// or `registry`. Consequently:
    /// - when `hermetic` is selected, excluding the omitted heavy tiers
    ///   (`!browser && !container && !registry`) selects all `unit` tests and
    ///   all `hermetic` non-unit tests plus any selected heavy tier;
    /// - when `hermetic` is not selected, an explicit disjunction of the
    ///   selected heavy tags (`browser || container`) runs only those tiers.
    pub(crate) fn vitest_tags_filter(tiers: &[Self]) -> Option<String> {
        if tiers.is_empty() {
            return None;
        }
        let want_hermetic = tiers.contains(&Self::Hermetic);
        let want_heavy = tiers.contains(&Self::Heavy);
        let selected_heavy: Vec<&'static str> = Self::VITEST_HEAVY_TIERS
            .into_iter()
            .filter(|tier| want_heavy || tiers.contains(tier))
            .map(Self::name)
            .collect();

        if want_hermetic {
            let excluded: Vec<String> = Self::VITEST_HEAVY_TIERS
                .into_iter()
                .map(Self::name)
                .filter(|name| !selected_heavy.contains(name))
                .map(|name| format!("!{name}"))
                .collect();
            if excluded.is_empty() {
                None
            } else {
                Some(excluded.join(" && "))
            }
        } else if selected_heavy.is_empty() {
            None
        } else {
            Some(selected_heavy.join(" || "))
        }
    }
}

/// Suite/gate profiles required alongside the four cost-tier profiles.
const REQUIRED_SUITE_PROFILES: [&str; 3] = ["t2", "smoke", "t3"];

/// Prints either a Rust cost-tier `default-filter` from `.config/nextest.toml`
/// or the static workspace proptest filterset (H6).
pub(crate) fn print_filter_expr(root: &Path, kind: PrintFilterKind) -> Result<String> {
    match kind {
        PrintFilterKind::Hermetic => tier_filter_expr(root, CostTier::Hermetic),
        PrintFilterKind::Browser => tier_filter_expr(root, CostTier::Browser),
        PrintFilterKind::Container => tier_filter_expr(root, CostTier::Container),
        PrintFilterKind::Heavy => tier_filter_expr(root, CostTier::Heavy),
        PrintFilterKind::Proptest => proptest_filter_expr(root),
    }
}

/// Reads the canonical `default-filter` expression for a cost tier from
/// `.config/nextest.toml`.
pub(crate) fn tier_filter_expr(root: &Path, tier: CostTier) -> Result<String> {
    let config_path = root.join(NEXTEST_CONFIG);
    let text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config: Table = toml::from_str(&text).context("parsing .config/nextest.toml as TOML")?;
    let profiles = config
        .get("profile")
        .and_then(Value::as_table)
        .context("`.config/nextest.toml` has no `[profile]` table")?;
    let filter = profile_default_filter(profiles, tier.name()).with_context(|| {
        format!(
            "profile `{}` has no `default-filter` in {NEXTEST_CONFIG}",
            tier.name()
        )
    })?;
    Ok(filter.trim().to_owned())
}

/// Validates that `.config/nextest.toml` defines all four cost-tier profiles
/// and three suite profiles, classifies every workspace `cargo metadata`
/// `kind == "test"` binary (each top-level `mod <name>;` in
/// `tests/<target>/main.rs` and every standalone test binary) into exactly one
/// cost tier with zero overlap and zero unknown entries, enforces that
/// `[profile.hermetic]` stays disjoint from `podman-containers` and
/// `browser-fleet` overrides, and verifies that every non-unit Vitest test
/// carries exactly one canonical cost tag (`hermetic`, `browser`, `container`,
/// `registry`) under `strictTags: true`.
pub(crate) fn check(root: &Path, cargo: &OsStr, rust_only: bool) -> Result<Vec<Finding>> {
    let config_path = root.join(NEXTEST_CONFIG);
    let nextest_toml = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let packages = metadata::packages(cargo, root)?;
    let workspace_modules = discover_workspace_it_modules(&packages)?;
    let smoke_ids = discover_smoke_journey_ids(root)?;
    let mut findings =
        check_workspace_with_smoke(&nextest_toml, &workspace_modules, smoke_ids.as_ref())?;
    if !rust_only {
        findings.extend(check_vitest_workspace(root)?);
    }
    findings.extend(check_doctest_crates(root, &packages)?);
    Ok(findings)
}

/// One Vitest test entry returned by `vitest-listing.mjs`.
#[derive(Debug, Deserialize)]
pub(crate) struct VitestListedTest {
    pub(crate) name: String,
    pub(crate) file: String,
    #[serde(default)]
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
}

/// Validates Vitest cost-tag declarations and non-unit test completeness in
/// `root` when the repository has a `vitest.config.ts`.
fn check_vitest_workspace(root: &Path) -> Result<Vec<Finding>> {
    let config_path = root.join(VITEST_CONFIG);
    if !config_path.is_file() {
        return Ok(Vec::new());
    }
    let config_text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let mut findings = check_vitest_config(&config_text);

    let vitest_rel = listing::node_bin("vitest");
    let vitest_bin = root.join(&vitest_rel);
    if !vitest_bin.is_file() {
        findings.push(Finding::new(
            "vitest-unavailable",
            VITEST_CONFIG,
            format!(
                "{} is missing; run `pnpm install` so `xtask test-tiers` can verify Vitest cost tags",
                vitest_rel.display()
            ),
        ));
        return Ok(findings);
    }

    let output = Command::new("node")
        .args([
            "--input-type=module",
            "--eval",
            listing::VITEST_LISTING_SCRIPT,
            "-",
        ])
        .current_dir(root)
        .output()
        .context("running node to collect Vitest test tags")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let errors: Vec<String> = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if errors.is_empty() {
            findings.push(Finding::new(
                "vitest-collection-failed",
                VITEST_CONFIG,
                format!("Vitest collection exited with status {}", output.status),
            ));
        } else {
            findings.extend(check_vitest_tests(&[], None, &errors));
        }
        return Ok(findings);
    }

    let mut tests: Vec<VitestListedTest> =
        serde_json::from_slice(&output.stdout).context("parsing Vitest test tag listing JSON")?;
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_prefix = format!("{}/", canonical_root.to_string_lossy().replace('\\', "/"));
    let raw_prefix = format!("{}/", root.to_string_lossy().replace('\\', "/"));
    for test in &mut tests {
        let normalized = test.file.replace('\\', "/");
        normalized
            .strip_prefix(&root_prefix)
            .or_else(|| normalized.strip_prefix(&raw_prefix))
            .unwrap_or(&normalized)
            .clone_into(&mut test.file);
    }
    findings.extend(check_vitest_tests(&tests, None, &[]));
    Ok(findings)
}

/// Checks that `vitest.config.ts` turns on `strictTags: true` and registers
/// every canonical Vitest cost tag (`hermetic`, `browser`, `container`,
/// `registry`).
pub(crate) fn check_vitest_config(config_text: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    if !config_text.contains("strictTags: true") {
        findings.push(Finding::new(
            "vitest-strict-tags-disabled",
            VITEST_CONFIG,
            "vitest.config.ts must enable `strictTags: true` so undeclared Vitest cost tags fail closed",
        ));
    }
    for tier in CostTier::VITEST_TIERS {
        let name = tier.name();
        let needle_double = format!("\"{name}\"");
        let needle_single = format!("'{name}'");
        if !config_text.contains(&needle_double) && !config_text.contains(&needle_single) {
            findings.push(Finding::new(
                "missing-vitest-cost-tag-config",
                format!("{VITEST_CONFIG}#{name}"),
                format!("vitest.config.ts must register canonical cost tag `{name}`"),
            ));
        }
    }
    findings
}

/// Pure validation core checking that every non-unit Vitest test carries
/// exactly one canonical cost tag (`hermetic`, `browser`, `container`,
/// `registry`) and fails closed on missing, conflicting, or undeclared tags.
pub(crate) fn check_vitest_tests(
    tests: &[VitestListedTest],
    declared_tags: Option<&BTreeSet<String>>,
    collection_errors: &[String],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for error in collection_errors {
        let kind = if error.contains("is not defined in the configuration")
            || error.contains("strictTags")
        {
            "undeclared-vitest-tag"
        } else {
            "vitest-collection-failed"
        };
        findings.push(Finding::new(kind, VITEST_CONFIG, error.clone()));
    }

    let canonical: BTreeSet<&str> = CostTier::VITEST_TIERS
        .into_iter()
        .map(CostTier::name)
        .collect();

    for test in tests {
        let subject = format!("vitest {} > {}", test.file, test.name);
        if let Some(allowed) = declared_tags {
            for tag in &test.tags {
                if !allowed.contains(tag) {
                    findings.push(Finding::new(
                        "undeclared-vitest-tag",
                        &subject,
                        format!(
                            "tag `{tag}` is not declared in {VITEST_CONFIG}; register it or use one of hermetic, browser, container, registry"
                        ),
                    ));
                }
            }
        }
        let is_unit = match test.project.as_deref() {
            Some("unit") => true,
            Some(_) => false,
            None => is_unit_vitest_path(&test.file),
        };
        if is_unit {
            continue;
        }
        let cost_tags: Vec<&str> = test
            .tags
            .iter()
            .map(String::as_str)
            .filter(|tag| canonical.contains(tag))
            .collect();
        match cost_tags.as_slice() {
            [] => findings.push(Finding::new(
                "missing-vitest-cost-tag",
                subject,
                "non-unit Vitest test carries no cost tag; add exactly one of `hermetic`, `browser`, `container`, or `registry`",
            )),
            [_] => {}
            multiple => findings.push(Finding::new(
                "conflicting-vitest-cost-tags",
                subject,
                format!(
                    "non-unit Vitest test carries conflicting cost tags ({}); each test must declare exactly one cost tag",
                    multiple.join(", ")
                ),
            )),
        }
    }
    findings
}

fn is_unit_vitest_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let in_src = normalized.starts_with("src/") || normalized.contains("/src/");
    in_src
        && normalized.ends_with(".test.ts")
        && !normalized.ends_with(".install.test.ts")
        && !normalized.ends_with(".visual.test.ts")
}

/// Discovers active `smoke = true` Journey IDs (canonicalized as `jNNN`) from
/// `journeys/J-*.toml` when the repository has a `journeys/` directory.
fn discover_smoke_journey_ids(root: &Path) -> Result<Option<BTreeSet<String>>> {
    let dir = root.join("journeys");
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut ids = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if !name.starts_with("J-")
            || !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let table: Table =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let active = table
            .get("status")
            .and_then(Value::as_str)
            .is_none_or(|status| status == "active");
        let smoke = table.get("smoke").and_then(Value::as_bool).unwrap_or(false);
        if active
            && smoke
            && let Some(id) = table.get("id").and_then(Value::as_str)
        {
            ids.insert(id.to_ascii_lowercase().replace('-', ""));
        }
    }
    Ok(Some(ids))
}

/// One integration test unit discovered from workspace `tests/` targets or
/// parsed from a `.config/nextest.toml` cost-tier `default-filter`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ItTarget {
    /// A top-level external `mod <module>;` inside a `tests/<target>/main.rs`
    /// binary, classified via `(binary_id(<pkg>::<target>) & test(/^(...|mod|...)::/))`.
    Module { binary_id: String, module: String },
    /// A standalone `tests/<target>.rs` binary, an explicit `[[test]]` binary,
    /// or a `tests/<target>/main.rs` binary with no external `mod <name>;`
    /// declarations, classified as a whole via `binary_id(<pkg>::<target>)`.
    StandaloneBinary { binary_id: String },
}

impl ItTarget {
    fn subject(&self) -> String {
        match self {
            Self::Module { binary_id, module } => format!("{binary_id}::{module}"),
            Self::StandaloneBinary { binary_id } => binary_id.clone(),
        }
    }
}

/// Discovers every workspace `cargo metadata` `kind == "test"` integration
/// test binary — both multi-module `tests/<target>/main.rs` binaries
/// (returning each declared top-level `mod`, or the whole binary if it has no
/// external `mod` declarations) and every other `kind == "test"` binary
/// (standalone `tests/*.rs` or explicit `[[test]]` targets anywhere in the
/// workspace) — keyed by nextest `binary_id` (`<package>::<target>`).
fn discover_workspace_it_modules(packages: &[metadata::Package]) -> Result<BTreeSet<ItTarget>> {
    let mut targets = BTreeSet::new();
    for package in packages {
        for target in &package.targets {
            if !target.kind.iter().any(|kind| kind == "test") || target.name == "common" {
                continue;
            }
            let src = &target.src_path;
            let is_it_main = src.file_name().is_some_and(|name| name == "main.rs")
                && src
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|dir| dir == target.name.as_str())
                && src
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .is_some_and(|dir| dir == "tests");
            let binary_id = format!("{}::{}", package.name, target.name);
            if is_it_main {
                let source = std::fs::read_to_string(src)
                    .with_context(|| format!("reading {}", src.display()))?;
                let modules = parse_mod_declarations(&source)
                    .with_context(|| format!("parsing {}", src.display()))?;
                if modules.is_empty() {
                    targets.insert(ItTarget::StandaloneBinary { binary_id });
                } else {
                    for module in modules {
                        targets.insert(ItTarget::Module {
                            binary_id: binary_id.clone(),
                            module,
                        });
                    }
                }
            } else {
                targets.insert(ItTarget::StandaloneBinary { binary_id });
            }
        }
    }
    Ok(targets)
}

/// Fail-closed soundness check for `_test-doctests`'s `doctest_crates=(...)`
/// allowlist in `ci/just/test.just` (Spec `#4378` / `#4383` GE5).
///
/// When `ci/just/test.just` is present, parses `doctest_crates=(...)`, verifies
/// every listed crate is a workspace library crate, and scans every workspace
/// library crate's Rust sources for doctest triggers:
/// - Rust fenced code blocks (following rustdoc's info-string rules),
/// - indented code blocks inside doc comments,
/// - `#[cfg(doctest)]` attributes, and
/// - `#[doc = include_str!(...)]` / `#![doc = include_str!(...)]`.
fn check_doctest_crates(root: &Path, packages: &[metadata::Package]) -> Result<Vec<Finding>> {
    let test_just_path = root.join(TEST_JUST);
    if !test_just_path.is_file() {
        return Ok(Vec::new());
    }
    let test_just = std::fs::read_to_string(&test_just_path)
        .with_context(|| format!("reading {}", test_just_path.display()))?;

    let mut findings = Vec::new();
    let Some(listed) = parse_doctest_crates(&test_just) else {
        findings.push(Finding::new(
            "missing-doctest-crates",
            TEST_JUST,
            "ci/just/test.just must define `doctest_crates=(...)` in `_test-doctests` so `xtask test-tiers` can verify doctest coverage",
        ));
        return Ok(findings);
    };

    let mut lib_roots: BTreeMap<String, Vec<&Path>> = BTreeMap::new();
    for package in packages {
        for target in &package.targets {
            let is_lib = target
                .kind
                .iter()
                .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"));
            if !is_lib {
                continue;
            }
            if let Some(dir) = target.src_path.parent() {
                lib_roots.entry(package.name.clone()).or_default().push(dir);
            }
        }
    }

    for crate_name in &listed {
        if !lib_roots.contains_key(crate_name) {
            findings.push(Finding::new(
                "unknown-doctest-crate",
                crate_name,
                format!(
                    "listed in `doctest_crates=(...)` in {TEST_JUST} but is not a workspace library crate"
                ),
            ));
        }
    }

    for (crate_name, dirs) in &lib_roots {
        if listed.contains(crate_name) {
            continue;
        }
        let mut trigger: Option<(String, &'static str)> = None;
        for dir in dirs {
            if let Some(found) = scan_dir_for_doctests(root, dir)? {
                trigger = Some(found);
                break;
            }
        }
        if let Some((rel_path, reason)) = trigger {
            findings.push(Finding::new(
                "unlisted-doctest-crate",
                crate_name,
                format!(
                    "{rel_path} contains a Rust doctest ({reason}), but `{crate_name}` is not listed in `doctest_crates=(...)` in {TEST_JUST}"
                ),
            ));
        }
    }

    Ok(findings)
}

/// Parses `doctest_crates=(crate-a crate-b ...)` from a non-comment line of
/// `ci/just/test.just`.
pub(crate) fn parse_doctest_crates(test_just: &str) -> Option<BTreeSet<String>> {
    let mut lines = test_just.lines();
    let mut collected = String::new();
    let mut found = false;
    while let Some(raw_line) = lines.next() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        let code = trimmed.split('#').next().unwrap_or("");
        if let Some(after) = code.strip_prefix("doctest_crates=(") {
            found = true;
            if let Some((inside, _)) = after.split_once(')') {
                collected.push_str(inside);
                break;
            }
            collected.push_str(after);
            collected.push('\n');
            for next_line in lines.by_ref() {
                let next_code = next_line.split('#').next().unwrap_or("");
                if let Some((inside, _)) = next_code.split_once(')') {
                    collected.push_str(inside);
                    break;
                }
                collected.push_str(next_code);
                collected.push('\n');
            }
            break;
        }
    }
    if !found {
        return None;
    }
    let mut crates = BTreeSet::new();
    for token in collected.split_whitespace() {
        let trimmed = token.trim_matches(|ch| ch == '"' || ch == '\'');
        if !trimmed.is_empty() {
            crates.insert(trimmed.to_owned());
        }
    }
    Some(crates)
}

/// Recursively scans `dir` for `.rs` files containing any Rust doctest trigger.
fn scan_dir_for_doctests(root: &Path, dir: &Path) -> Result<Option<(String, &'static str)>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut entries: Vec<std::path::PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        entries.push(entry?.path());
    }
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if let Some(found) = scan_dir_for_doctests(root, &path)? {
                return Ok(Some(found));
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            if let Some(reason) = source_doctest_trigger(&source) {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                return Ok(Some((rel, reason)));
            }
        }
    }
    Ok(None)
}

/// Returns the first doctest trigger found in a Rust source file, if any.
pub(crate) fn source_doctest_trigger(source: &str) -> Option<&'static str> {
    let attrs = inspect_doctest_attrs(source);
    if attrs.has_cfg_doctest {
        return Some("#[cfg(doctest)]");
    }
    if attrs.has_doc_include_str {
        return Some("#[doc = include_str!(...)]");
    }
    for block in extract_doc_blocks(source) {
        if let Some(reason) = doc_block_trigger(&block) {
            return Some(reason);
        }
    }
    None
}

#[derive(Default)]
struct DoctestAttrs {
    has_cfg_doctest: bool,
    has_doc_include_str: bool,
}

/// Inspects a Rust source file for `#[cfg(... doctest ...)]` and
/// `#[doc = include_str!(...)]` attributes via `syn::parse_file` AST traversal
/// (plus `proc_macro2::TokenStream` scanning inside macro invocations and as a
/// comment/string-safe fallback for incomplete snippets).
fn inspect_doctest_attrs(source: &str) -> DoctestAttrs {
    struct Visitor {
        found: DoctestAttrs,
    }
    impl<'ast> syn::visit::Visit<'ast> for Visitor {
        fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
            check_syn_meta(&attr.meta, &mut self.found);
        }

        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.path.is_ident("stringify") {
                return;
            }
            scan_token_stream_for_doctest_attrs(mac.tokens.clone(), &mut self.found);
        }
    }

    if let Ok(file) = syn::parse_file(source) {
        let mut visitor = Visitor {
            found: DoctestAttrs::default(),
        };
        syn::visit::visit_file(&mut visitor, &file);
        return visitor.found;
    }

    let mut found = DoctestAttrs::default();
    if let Ok(stream) = source.parse::<proc_macro2::TokenStream>() {
        scan_token_stream_for_doctest_attrs(stream, &mut found);
    }
    found
}

fn check_syn_meta(meta: &syn::Meta, found: &mut DoctestAttrs) {
    match meta {
        syn::Meta::List(list) if list.path.is_ident("cfg") => {
            let matches_cfg = list.parse_args::<syn::Meta>().map_or_else(
                |_| token_stream_has_ident(list.tokens.clone(), "doctest"),
                |inner| cfg_meta_mentions_doctest(&inner, false),
            );
            if matches_cfg {
                found.has_cfg_doctest = true;
            }
        }
        syn::Meta::List(list) if list.path.is_ident("cfg_attr") => {
            if let Ok(nested) = list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            ) {
                let mut iter = nested.iter();
                let mut excludes_doctest = false;
                if let Some(predicate) = iter.next() {
                    if cfg_meta_mentions_doctest(predicate, false) {
                        found.has_cfg_doctest = true;
                    }
                    excludes_doctest = cfg_meta_excludes_doctest(predicate, false);
                }
                if !excludes_doctest {
                    for attr_meta in iter {
                        check_syn_meta(attr_meta, found);
                    }
                }
            } else {
                check_cfg_attr_tokens(list.tokens.clone(), found);
            }
        }
        syn::Meta::NameValue(nv)
            if nv.path.is_ident("doc") && expr_mentions_include_str(&nv.value) =>
        {
            found.has_doc_include_str = true;
        }
        _ => {}
    }
}

fn cfg_meta_mentions_doctest(meta: &syn::Meta, negated: bool) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("doctest") && !negated,
        syn::Meta::List(list) => {
            let Ok(nested) = list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            ) else {
                return !negated && token_stream_has_ident(list.tokens.clone(), "doctest");
            };
            let next_negated = if list.path.is_ident("not") {
                !negated
            } else {
                negated
            };
            nested
                .iter()
                .any(|item| cfg_meta_mentions_doctest(item, next_negated))
        }
        syn::Meta::NameValue(_) => false,
    }
}

fn cfg_meta_excludes_doctest(meta: &syn::Meta, negated: bool) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("doctest") && negated,
        syn::Meta::List(list) => {
            let Ok(nested) = list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            ) else {
                return false;
            };
            if list.path.is_ident("not") {
                nested.len() == 1
                    && nested
                        .first()
                        .is_some_and(|item| cfg_meta_excludes_doctest(item, !negated))
            } else if list.path.is_ident("all") {
                if negated {
                    !nested.is_empty()
                        && nested
                            .iter()
                            .all(|item| cfg_meta_excludes_doctest(item, true))
                } else {
                    nested
                        .iter()
                        .any(|item| cfg_meta_excludes_doctest(item, false))
                }
            } else if list.path.is_ident("any") {
                if negated {
                    nested
                        .iter()
                        .any(|item| cfg_meta_excludes_doctest(item, true))
                } else {
                    !nested.is_empty()
                        && nested
                            .iter()
                            .all(|item| cfg_meta_excludes_doctest(item, false))
                }
            } else {
                false
            }
        }
        syn::Meta::NameValue(_) => false,
    }
}

/// Token-level fallback for `#[cfg_attr(pred, ...)]` whose attribute items
/// include syntax `syn::Meta` rejects (such as Edition 2024 keyword-headed
/// attributes like `unsafe(no_mangle)`).
fn check_cfg_attr_tokens(stream: proc_macro2::TokenStream, found: &mut DoctestAttrs) {
    let mut segments: Vec<Vec<proc_macro2::TokenTree>> = vec![Vec::new()];
    for token in stream {
        if let proc_macro2::TokenTree::Punct(ref p) = token
            && p.as_char() == ','
        {
            segments.push(Vec::new());
            continue;
        }
        if let Some(current) = segments.last_mut() {
            current.push(token);
        }
    }
    let Some((pred_tokens, attr_segments)) = segments.split_first() else {
        return;
    };
    let pred_stream: proc_macro2::TokenStream = pred_tokens.iter().cloned().collect();
    let excludes_doctest = if let Ok(pred_meta) = syn::parse2::<syn::Meta>(pred_stream.clone()) {
        if cfg_meta_mentions_doctest(&pred_meta, false) {
            found.has_cfg_doctest = true;
        }
        cfg_meta_excludes_doctest(&pred_meta, false)
    } else {
        if token_stream_has_ident(pred_stream, "doctest") {
            found.has_cfg_doctest = true;
        }
        false
    };
    if excludes_doctest {
        return;
    }
    for attr_tokens in attr_segments {
        if attr_tokens.is_empty() {
            continue;
        }
        let attr_stream: proc_macro2::TokenStream = attr_tokens.iter().cloned().collect();
        if let Ok(attr_meta) = syn::parse2::<syn::Meta>(attr_stream.clone()) {
            check_syn_meta(&attr_meta, found);
        } else if token_stream_has_include_str_macro(attr_stream) {
            found.has_doc_include_str = true;
        }
    }
}

fn expr_mentions_include_str(expr: &syn::Expr) -> bool {
    let syn::Expr::Macro(expr_mac) = expr else {
        return false;
    };
    if expr_mac
        .mac
        .path
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "include_str")
    {
        return true;
    }
    token_stream_has_include_str_macro(expr_mac.mac.tokens.clone())
}

fn scan_token_stream_for_doctest_attrs(stream: proc_macro2::TokenStream, found: &mut DoctestAttrs) {
    let tokens: Vec<proc_macro2::TokenTree> = stream.into_iter().collect();
    for (idx, token) in tokens.iter().enumerate() {
        if let proc_macro2::TokenTree::Punct(p) = token
            && p.as_char() == '#'
        {
            let mut next = idx + 1;
            if let Some(proc_macro2::TokenTree::Punct(bang)) = tokens.get(next)
                && bang.as_char() == '!'
            {
                next += 1;
            }
            if let Some(proc_macro2::TokenTree::Group(group)) = tokens.get(next)
                && group.delimiter() == proc_macro2::Delimiter::Bracket
                && let Ok(meta) = syn::parse2::<syn::Meta>(group.stream())
            {
                check_syn_meta(&meta, found);
            }
        }
        if let proc_macro2::TokenTree::Group(group) = token {
            scan_token_stream_for_doctest_attrs(group.stream(), found);
        }
    }
}

fn token_stream_has_ident(stream: proc_macro2::TokenStream, target: &str) -> bool {
    for token in stream {
        match token {
            proc_macro2::TokenTree::Ident(ident) if ident == target => return true,
            proc_macro2::TokenTree::Group(group)
                if token_stream_has_ident(group.stream(), target) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn token_stream_has_include_str_macro(stream: proc_macro2::TokenStream) -> bool {
    let tokens: Vec<proc_macro2::TokenTree> = stream.into_iter().collect();
    for (idx, token) in tokens.iter().enumerate() {
        match token {
            proc_macro2::TokenTree::Ident(ident) if ident == "include_str" => {
                if let Some(proc_macro2::TokenTree::Punct(bang)) = tokens.get(idx + 1)
                    && bang.as_char() == '!'
                    && matches!(tokens.get(idx + 2), Some(proc_macro2::TokenTree::Group(_)))
                {
                    return true;
                }
            }
            proc_macro2::TokenTree::Group(group)
                if token_stream_has_include_str_macro(group.stream()) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Extracts contiguous doc comment blocks (`///`, `//!`, `/** ... */`,
/// `/*! ... */`) from Rust source, preserving raw lines for markdown analysis.
fn extract_doc_blocks(source: &str) -> Vec<Vec<String>> {
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_kind: Option<&str> = None;
    let mut in_block_doc = false;
    let mut block_doc_lines: Vec<String> = Vec::new();

    for raw_line in source.lines() {
        if in_block_doc {
            if let Some(end) = raw_line.find("*/") {
                block_doc_lines.push(strip_block_doc_star(&raw_line[..end]).to_owned());
                blocks.push(std::mem::take(&mut block_doc_lines));
                in_block_doc = false;
            } else {
                block_doc_lines.push(strip_block_doc_star(raw_line).to_owned());
            }
            continue;
        }

        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("///") && !trimmed.starts_with("////") {
            if current_kind != Some("///") && !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            current_kind = Some("///");
            current.push(trimmed[3..].to_owned());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("//!") {
            if current_kind != Some("//!") && !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            current_kind = Some("//!");
            current.push(rest.to_owned());
            continue;
        }

        if !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
            current_kind = None;
        }

        let block_start = if trimmed.starts_with("/**")
            && !trimmed.starts_with("/***")
            && !trimmed.starts_with("/**/")
        {
            Some(&trimmed[3..])
        } else {
            trimmed.strip_prefix("/*!")
        };
        if let Some(rest) = block_start {
            if let Some(end) = rest.find("*/") {
                blocks.push(vec![rest[..end].to_owned()]);
            } else {
                in_block_doc = true;
                block_doc_lines.push(rest.to_owned());
            }
        }
    }

    if !current.is_empty() {
        blocks.push(current);
    }
    if !block_doc_lines.is_empty() {
        blocks.push(block_doc_lines);
    }
    blocks
}

fn strip_block_doc_star(line: &str) -> &str {
    let trimmed = line.trim_start();
    trimmed.strip_prefix('*').unwrap_or(line)
}

/// Scans one unindented doc comment block for Rust fenced code blocks or
/// `CommonMark` indented code blocks.
fn doc_block_trigger(raw_lines: &[String]) -> Option<&'static str> {
    let min_indent = raw_lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.bytes().take_while(|b| *b == b' ').count())
        .min()
        .unwrap_or(0);

    let mut active_fence: Option<(u8, usize)> = None;
    let mut prev_blank = true;
    let mut in_list_item = false;

    for raw in raw_lines {
        let line = if raw.trim().is_empty() {
            ""
        } else {
            let strip = min_indent.min(raw.bytes().take_while(|b| *b == b' ').count());
            &raw[strip..]
        };

        if let Some((fence_char, fence_len)) = active_fence {
            let trimmed_start = line.trim_start_matches(' ');
            let leading = line.len() - trimmed_start.len();
            if leading <= 3 {
                let run = trimmed_start
                    .bytes()
                    .take_while(|b| *b == fence_char)
                    .count();
                if run >= fence_len && trimmed_start[run..].trim().is_empty() {
                    active_fence = None;
                    prev_blank = false;
                }
            }
            continue;
        }

        if line.is_empty() {
            prev_blank = true;
            continue;
        }

        // Check for fenced code block opening (up to 3 leading spaces).
        let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
        let after_spaces = &line[leading_spaces..];
        if leading_spaces <= 3 {
            let first = after_spaces.as_bytes().first().copied();
            if matches!(first, Some(b'`' | b'~')) {
                let fence_char = first.unwrap_or(b'`');
                let run = after_spaces
                    .bytes()
                    .take_while(|b| *b == fence_char)
                    .count();
                if run >= 3 {
                    let info = after_spaces[run..].trim();
                    // CommonMark: backtick fence info strings cannot contain backticks.
                    if fence_char != b'`' || !info.contains('`') {
                        if is_rustdoc_fence_info(info) {
                            return Some("Rust fenced doc block");
                        }
                        active_fence = Some((fence_char, run));
                        prev_blank = false;
                        in_list_item = false;
                        continue;
                    }
                }
            }
        }

        // CommonMark indented code block: 4+ spaces or leading tab after a blank
        // line (or at start of doc block) when not continuing a list item.
        let is_indented = leading_spaces >= 4 || line.starts_with('\t');
        if prev_blank && is_indented && !in_list_item {
            return Some("indented doc code block");
        }

        in_list_item = is_list_item_start(after_spaces) || (in_list_item && leading_spaces >= 2);
        prev_blank = false;
    }

    None
}

fn is_list_item_start(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && trimmed
            .as_bytes()
            .get(digits)
            .is_some_and(|b| *b == b'.' || *b == b')')
        && trimmed
            .as_bytes()
            .get(digits + 1)
            .is_some_and(|b| *b == b' ' || *b == b'\t')
}

/// Applies rustdoc's fenced code block language-tag rules (`LangString`):
/// an empty info string or one containing only recognized rustdoc attributes
/// (`rust`, `no_run`, `should_panic`, `ignore`, `ignore-*`, `compile_fail`,
/// `edition2015`..`edition2024`, `standalone_crate`, `test_harness`,
/// `allow_fail`, or `E0NNN` error codes) is compiled/tested as a Rust doctest.
fn is_rustdoc_fence_info(info: &str) -> bool {
    let tokens: Vec<&str> = info
        .split([',', ' ', '\t'])
        .map(str::trim)
        .filter(|tok| !tok.is_empty())
        .collect();
    if tokens.is_empty() {
        return true;
    }
    tokens.iter().all(|tok| is_rustdoc_token(tok))
}

fn is_rustdoc_token(token: &str) -> bool {
    matches!(
        token,
        "rust"
            | "no_run"
            | "should_panic"
            | "ignore"
            | "compile_fail"
            | "edition2015"
            | "edition2018"
            | "edition2021"
            | "edition2024"
            | "standalone_crate"
            | "test_harness"
            | "allow_fail"
    ) || token.starts_with("ignore-")
        || (token.len() == 5
            && token.starts_with('E')
            && token[1..].bytes().all(|b| b.is_ascii_digit()))
}

/// Pure validation core comparing `.config/nextest.toml` against the workspace
/// `tests/` integration target inventory.
#[cfg(test)]
pub(crate) fn check_workspace(
    nextest_toml: &str,
    workspace_targets: &BTreeSet<ItTarget>,
) -> Result<Vec<Finding>> {
    check_workspace_with_smoke(nextest_toml, workspace_targets, None)
}

/// Pure validation core comparing `.config/nextest.toml` against the workspace
/// `tests/` integration target inventory, `[profile.t2]`/`[profile.hermetic]`
/// parity, and optional `[profile.smoke]` Journey ID parity.
pub(crate) fn check_workspace_with_smoke(
    nextest_toml: &str,
    workspace_targets: &BTreeSet<ItTarget>,
    smoke_journey_ids: Option<&BTreeSet<String>>,
) -> Result<Vec<Finding>> {
    let config: Table =
        toml::from_str(nextest_toml).context("parsing .config/nextest.toml as TOML")?;
    let empty = Table::new();
    let profiles = config
        .get("profile")
        .and_then(Value::as_table)
        .unwrap_or(&empty);

    let mut findings = Vec::new();
    check_required_suite_profiles(profiles, &mut findings);

    let mut assigned: BTreeMap<ItTarget, CostTier> = BTreeMap::new();
    let mut hermetic_raw: BTreeSet<ItTarget> = BTreeSet::new();
    for tier in CostTier::RUST_TIERS {
        let Some(filter) = profile_default_filter(profiles, tier.name()) else {
            findings.push(Finding::new(
                "missing-cost-profile",
                format!("{NEXTEST_CONFIG}#profile.{}", tier.name()),
                format!(
                    "cost tier profile `{}` must define `default-filter` in {NEXTEST_CONFIG}",
                    tier.name()
                ),
            ));
            continue;
        };
        let parsed = match parse_tier_filter(filter) {
            Ok(parsed) => parsed,
            Err(error) => {
                findings.push(Finding::new(
                    "invalid-cost-filter",
                    format!("{NEXTEST_CONFIG}#profile.{}", tier.name()),
                    format!("{error:#}"),
                ));
                continue;
            }
        };
        for target in parsed {
            if tier == CostTier::Hermetic {
                hermetic_raw.insert(target.clone());
            }
            if let Some(previous) = assigned.insert(target.clone(), tier) {
                findings.push(Finding::new(
                    "overlapping-it-module",
                    target.subject(),
                    format!(
                        "classified in both `{}` and `{}`; each integration test module or standalone binary must belong to exactly one cost tier",
                        previous.name(),
                        tier.name()
                    ),
                ));
            }
            if !workspace_targets.contains(&target) {
                let message = match &target {
                    ItTarget::Module { binary_id, module } => format!(
                        "listed in profile `{}` but no `mod {module};` exists in {binary_id}'s main.rs",
                        tier.name()
                    ),
                    ItTarget::StandaloneBinary { binary_id } => format!(
                        "listed in profile `{}` but no standalone test binary `{binary_id}` exists in the workspace",
                        tier.name()
                    ),
                };
                findings.push(Finding::new("unknown-it-module", target.subject(), message));
            }
        }
    }

    for target in workspace_targets {
        if !assigned.contains_key(target) {
            findings.push(Finding::new(
                "unclassified-it-module",
                target.subject(),
                format!(
                    "no cost tier profile (hermetic, browser, container, heavy) in {NEXTEST_CONFIG} classifies `{}`",
                    target.subject()
                ),
            ));
        }
    }

    check_hermetic_non_hermetic_group_disjointness(profiles, &hermetic_raw, &mut findings);
    check_t2_hermetic_parity(profiles, &hermetic_raw, &mut findings);
    if let Some(expected_smoke) = smoke_journey_ids {
        check_smoke_profile_parity(profiles, expected_smoke, &mut findings);
    }

    Ok(findings)
}

fn check_required_suite_profiles(profiles: &Table, findings: &mut Vec<Finding>) {
    for suite in REQUIRED_SUITE_PROFILES {
        if profile_default_filter(profiles, suite).is_none() {
            findings.push(Finding::new(
                "missing-suite-profile",
                format!("{NEXTEST_CONFIG}#profile.{suite}"),
                format!("profile `{suite}` must define `default-filter` in {NEXTEST_CONFIG}"),
            ));
        }
    }
}

/// Non-hermetic nextest `test-group` names that must remain disjoint from
/// `[profile.hermetic]` (and therefore `[profile.t2]`).
const NON_HERMETIC_TEST_GROUPS: [&str; 2] = ["podman-containers", "browser-fleet"];

/// Scoped target selector parsed from a nextest `[[profile.*.overrides]]`
/// filter. Every selector is scoped to an exact `binary_id` or `package` so
/// standalone integration binaries with inline `mod` blocks cannot slip past
/// disjointness checks.
#[derive(Debug, PartialEq, Eq)]
enum OverrideSelector {
    Binary { binary_id: String },
    BinaryModule { binary_id: String, module: String },
    Package { package: String },
    PackageModule { package: String, module: String },
}

/// Intermediate selector algebra evaluated across `|`/`or` and `&`/`and`
/// expressions before verifying every resulting selector is binary- or
/// package-scoped.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ParsedSelector {
    AnyTestBinary,
    AnyBinaryModule { module: String },
    Binary { binary_id: String },
    BinaryModule { binary_id: String, module: String },
    Package { package: String },
    PackageModule { package: String, module: String },
}

impl OverrideSelector {
    fn overlaps(&self, target: &ItTarget) -> bool {
        match (self, target) {
            (
                Self::Binary { binary_id: a },
                ItTarget::StandaloneBinary { binary_id: b } | ItTarget::Module { binary_id: b, .. },
            )
            | (
                Self::BinaryModule { binary_id: a, .. },
                ItTarget::StandaloneBinary { binary_id: b },
            ) => a == b,
            (
                Self::BinaryModule {
                    binary_id: a,
                    module: ma,
                },
                ItTarget::Module {
                    binary_id: b,
                    module: mb,
                },
            ) => a == b && ma == mb,
            (
                Self::Package { package } | Self::PackageModule { package, .. },
                ItTarget::StandaloneBinary { binary_id },
            )
            | (Self::Package { package }, ItTarget::Module { binary_id, .. }) => {
                binary_id_matches_package(binary_id, package)
            }
            (
                Self::PackageModule {
                    package,
                    module: ma,
                },
                ItTarget::Module {
                    binary_id,
                    module: mb,
                },
            ) => binary_id_matches_package(binary_id, package) && ma == mb,
        }
    }
}

fn binary_id_matches_package(binary_id: &str, package: &str) -> bool {
    binary_id
        .strip_prefix(package)
        .is_some_and(|rest| rest.starts_with("::"))
}

/// Verifies that `hermetic ∩ (podman-containers ∪ browser-fleet) = ∅` across
/// overrides inherited by or attached to `[profile.hermetic]` / `[profile.t2]`.
fn check_hermetic_non_hermetic_group_disjointness(
    profiles: &Table,
    hermetic_set: &BTreeSet<ItTarget>,
    findings: &mut Vec<Finding>,
) {
    let mut reported: BTreeSet<(String, &'static str)> = BTreeSet::new();
    for profile_name in ["default", "hermetic", "t2"] {
        let Some(overrides) = profiles
            .get(profile_name)
            .and_then(Value::as_table)
            .and_then(|profile| profile.get("overrides"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for entry in overrides {
            let Some(table) = entry.as_table() else {
                continue;
            };
            let Some(group_raw) = table.get("test-group").and_then(Value::as_str) else {
                continue;
            };
            let Some(&group) = NON_HERMETIC_TEST_GROUPS
                .iter()
                .find(|candidate| **candidate == group_raw)
            else {
                continue;
            };
            let Some(filter) = table.get("filter").and_then(Value::as_str) else {
                findings.push(Finding::new(
                    "invalid-override-filter",
                    format!("{NEXTEST_CONFIG}#profile.{profile_name}.overrides.{group}"),
                    format!("override for test-group `{group}` is missing a string `filter`"),
                ));
                continue;
            };
            let selectors = match parse_override_filter(filter) {
                Ok(parsed) => parsed,
                Err(error) => {
                    findings.push(Finding::new(
                        "invalid-override-filter",
                        format!("{NEXTEST_CONFIG}#profile.{profile_name}.overrides.{group}"),
                        format!("{error:#}"),
                    ));
                    continue;
                }
            };
            for target in hermetic_set {
                if selectors.iter().any(|sel| sel.overlaps(target)) {
                    let subject = target.subject();
                    if reported.insert((subject.clone(), group)) {
                        findings.push(Finding::new(
                            "hermetic-non-hermetic-group-overlap",
                            subject,
                            format!(
                                "classified in [profile.hermetic] but assigned to non-hermetic test-group `{group}` in {NEXTEST_CONFIG}; move it out of [profile.hermetic]/[profile.t2] into the matching non-hermetic tier"
                            ),
                        ));
                    }
                }
            }
        }
    }
}

fn parse_override_filter(expr: &str) -> Result<Vec<OverrideSelector>> {
    let trimmed = expr.trim();
    if trimmed == "none()" {
        return Ok(Vec::new());
    }
    let parsed = parse_override_expr(trimmed)?;
    let mut selectors = Vec::with_capacity(parsed.len());
    for sel in parsed {
        let scoped = match sel {
            ParsedSelector::Binary { binary_id } => OverrideSelector::Binary { binary_id },
            ParsedSelector::BinaryModule { binary_id, module } => {
                OverrideSelector::BinaryModule { binary_id, module }
            }
            ParsedSelector::Package { package } => OverrideSelector::Package { package },
            ParsedSelector::PackageModule { package, module } => {
                OverrideSelector::PackageModule { package, module }
            }
            ParsedSelector::AnyTestBinary | ParsedSelector::AnyBinaryModule { .. } => {
                bail!(
                    "non-hermetic test-group override must scope by `binary_id(...)` or `package(...)`, got `{expr}`"
                );
            }
        };
        selectors.push(scoped);
    }
    Ok(selectors)
}

fn parse_override_expr(expr: &str) -> Result<Vec<ParsedSelector>> {
    let trimmed = strip_outer_parens(expr.trim());
    if trimmed.is_empty() {
        bail!("empty non-hermetic test-group override filter");
    }
    let disjuncts = split_top_level_bool(trimmed, b'|', "or")?;
    if disjuncts.len() > 1 {
        let mut selectors = Vec::new();
        for part in disjuncts {
            selectors.extend(parse_override_expr(part)?);
        }
        return Ok(selectors);
    }
    let conjuncts = split_top_level_bool(trimmed, b'&', "and")?;
    if conjuncts.len() > 1 {
        let mut acc = parse_override_expr(conjuncts[0])?;
        for part in &conjuncts[1..] {
            let rhs = parse_override_expr(part)?;
            let mut next = Vec::with_capacity(acc.len().saturating_mul(rhs.len()));
            for lhs_sel in &acc {
                for rhs_sel in &rhs {
                    next.push(intersect_parsed_selectors(lhs_sel, rhs_sel, trimmed)?);
                }
            }
            acc = next;
        }
        return Ok(acc);
    }
    parse_override_predicate(trimmed)
}

fn intersect_parsed_selectors(
    lhs: &ParsedSelector,
    rhs: &ParsedSelector,
    raw: &str,
) -> Result<ParsedSelector> {
    match (lhs, rhs) {
        (ParsedSelector::AnyTestBinary, other) | (other, ParsedSelector::AnyTestBinary) => {
            Ok(other.clone())
        }
        (ParsedSelector::Binary { binary_id }, ParsedSelector::AnyBinaryModule { module })
        | (ParsedSelector::AnyBinaryModule { module }, ParsedSelector::Binary { binary_id }) => {
            Ok(ParsedSelector::BinaryModule {
                binary_id: binary_id.clone(),
                module: module.clone(),
            })
        }
        (ParsedSelector::Package { package }, ParsedSelector::AnyBinaryModule { module })
        | (ParsedSelector::AnyBinaryModule { module }, ParsedSelector::Package { package }) => {
            Ok(ParsedSelector::PackageModule {
                package: package.clone(),
                module: module.clone(),
            })
        }
        (
            ParsedSelector::BinaryModule {
                binary_id,
                module: ma,
            },
            ParsedSelector::AnyBinaryModule { module: mb },
        )
        | (
            ParsedSelector::AnyBinaryModule { module: mb },
            ParsedSelector::BinaryModule {
                binary_id,
                module: ma,
            },
        ) if ma == mb => Ok(ParsedSelector::BinaryModule {
            binary_id: binary_id.clone(),
            module: ma.clone(),
        }),
        (
            ParsedSelector::PackageModule {
                package,
                module: ma,
            },
            ParsedSelector::AnyBinaryModule { module: mb },
        )
        | (
            ParsedSelector::AnyBinaryModule { module: mb },
            ParsedSelector::PackageModule {
                package,
                module: ma,
            },
        ) if ma == mb => Ok(ParsedSelector::PackageModule {
            package: package.clone(),
            module: ma.clone(),
        }),
        (
            ParsedSelector::AnyBinaryModule { module: ma },
            ParsedSelector::AnyBinaryModule { module: mb },
        ) if ma == mb => Ok(ParsedSelector::AnyBinaryModule { module: ma.clone() }),
        _ => bail!("unsupported or conflicting conjunction in override filter `{raw}`"),
    }
}

fn parse_override_predicate(factor: &str) -> Result<Vec<ParsedSelector>> {
    if let Some(inner) = factor
        .strip_prefix("binary_id(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let binary_id = parse_binary_id_strict(inner, factor)?;
        return Ok(vec![ParsedSelector::Binary { binary_id }]);
    }
    if let Some(inner) = factor
        .strip_prefix("package(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let package = parse_package_strict(inner, factor)?;
        return Ok(vec![ParsedSelector::Package { package }]);
    }
    if let Some(inner) = factor
        .strip_prefix("kind(")
        .and_then(|s| s.strip_suffix(')'))
    {
        parse_kind_strict(inner, factor)?;
        return Ok(vec![ParsedSelector::AnyTestBinary]);
    }
    if let Some(inner) = factor
        .strip_prefix("test(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let mods = parse_override_test_inner(inner.trim(), factor)?;
        return Ok(mods
            .into_iter()
            .map(|module| ParsedSelector::AnyBinaryModule { module })
            .collect());
    }
    bail!("unsupported non-hermetic test-group override filter `{factor}`")
}

fn is_cargo_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_binary_id_strict(inner: &str, raw: &str) -> Result<String> {
    let trimmed = inner.trim();
    let normalized = trimmed.strip_prefix('=').unwrap_or(trimmed);
    let Some((pkg, target)) = normalized.split_once("::") else {
        bail!("expected `<pkg>::<target>` binary_id, got `{raw}`");
    };
    if !is_cargo_name(pkg) || !is_cargo_name(target) {
        bail!("unsupported or invalid binary_id selector `{raw}`");
    }
    Ok(normalized.to_owned())
}

fn parse_package_strict(inner: &str, raw: &str) -> Result<String> {
    let trimmed = inner.trim();
    let normalized = trimmed.strip_prefix('=').unwrap_or(trimmed);
    if !is_cargo_name(normalized) {
        bail!("unsupported or invalid package selector `{raw}`");
    }
    Ok(normalized.to_owned())
}

fn parse_kind_strict(inner: &str, raw: &str) -> Result<()> {
    let trimmed = inner.trim();
    let normalized = trimmed.strip_prefix('=').unwrap_or(trimmed);
    if normalized != "test" {
        bail!("unsupported kind selector `{raw}` in non-hermetic test-group override");
    }
    Ok(())
}

fn parse_override_test_inner(inner: &str, raw: &str) -> Result<Vec<String>> {
    if let Some(regex) = inner.strip_prefix('/').and_then(|s| s.strip_suffix('/')) {
        if has_unescaped_slash_or_trailing_escape(regex) {
            bail!("unescaped `/` or trailing escape in regex `{raw}`");
        }
        let anchored = regex
            .strip_prefix('^')
            .with_context(|| format!("expected anchored `^` regex in `{raw}`"))?;
        validate_anchored_regex_structure(anchored, raw)?;
        if anchored.starts_with('(') {
            let (group_body, suffix) = split_leading_regex_group(anchored, raw)?;
            let branches = split_regex_top_level_alternation(group_body, raw)?;
            let mut modules = Vec::with_capacity(branches.len());
            if suffix.starts_with("::") {
                for branch in branches {
                    let module = branch.split_once("::").map_or(branch, |(m, _)| m);
                    if !is_ident(module) {
                        bail!("invalid module identifier `{module}` in `{raw}`");
                    }
                    modules.push(module.to_owned());
                }
            } else if suffix.is_empty() || suffix == "$" {
                for branch in branches {
                    let Some((module, _)) = branch.split_once("::") else {
                        bail!("expected `<module>::` prefix in branch `{branch}` of `{raw}`");
                    };
                    if !is_ident(module) {
                        bail!("invalid module identifier `{module}` in `{raw}`");
                    }
                    modules.push(module.to_owned());
                }
            } else {
                bail!("unsupported post-group suffix `{suffix}` in `{raw}`");
            }
            return Ok(modules);
        }
        let Some((module, _)) = anchored.split_once("::") else {
            bail!("expected `<module>::` prefix in `{raw}`");
        };
        if !is_ident(module) {
            bail!("invalid module identifier `{module}` in `{raw}`");
        }
        return Ok(vec![module.to_owned()]);
    }
    if let Some(exact) = inner.strip_prefix('=') {
        if exact.contains(['(', ')', '|', '&', '/', ' ', '\t', '\n', '\r']) {
            bail!("unsupported exact test selector `{raw}`");
        }
        let Some((module, rest)) = exact.split_once("::") else {
            bail!("expected `=<module>::...` in `{raw}`");
        };
        if !is_ident(module) || rest.is_empty() {
            bail!("invalid module identifier `{module}` in `{raw}`");
        }
        return Ok(vec![module.to_owned()]);
    }
    bail!("unsupported test selector `{raw}` in non-hermetic test-group override")
}

fn has_unescaped_slash_or_trailing_escape(regex: &str) -> bool {
    let bytes = regex.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 == bytes.len() {
                    return true;
                }
                i += 2;
            }
            b'/' => return true,
            _ => i += 1,
        }
    }
    false
}

fn is_closing_regex_class(bytes: &[u8], i: usize, class_start: usize) -> bool {
    bytes[i] == b']'
        && i > class_start + 1
        && !(i == class_start + 2 && bytes[class_start + 1] == b'^')
}

/// Verifies balanced parentheses/character classes and rejects top-level `|`
/// alternation (`^a::x|b::y` leaves `b::y` unanchored in Rust regex).
fn validate_anchored_regex_structure(anchored: &str, raw: &str) -> Result<()> {
    let bytes = anchored.as_bytes();
    let mut depth: usize = 0;
    let mut in_class = false;
    let mut class_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if i + 1 == bytes.len() {
                bail!("dangling escape in `{raw}`");
            }
            i += 2;
            continue;
        }
        if in_class {
            if is_closing_regex_class(bytes, i, class_start) {
                in_class = false;
            }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    class_start = i;
                }
                b'(' => depth += 1,
                b')' => {
                    depth = depth
                        .checked_sub(1)
                        .with_context(|| format!("unmatched `)` in `{raw}`"))?;
                }
                b'|' if depth == 0 => {
                    bail!("unanchored top-level `|` alternation in `{raw}`");
                }
                _ => {}
            }
        }
        i += 1;
    }
    if depth != 0 || in_class {
        bail!("unbalanced regex delimiters in `{raw}`");
    }
    Ok(())
}

fn split_leading_regex_group<'a>(anchored: &'a str, raw: &str) -> Result<(&'a str, &'a str)> {
    let bytes = anchored.as_bytes();
    let mut depth: usize = 0;
    let mut in_class = false;
    let mut class_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if is_closing_regex_class(bytes, i, class_start) {
                in_class = false;
            }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    class_start = i;
                }
                b'(' => depth += 1,
                b')' => {
                    depth = depth
                        .checked_sub(1)
                        .with_context(|| format!("unmatched `)` in `{raw}`"))?;
                    if depth == 0 {
                        return Ok((&anchored[1..i], &anchored[i + 1..]));
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    bail!("unclosed group in `{raw}`")
}

fn split_regex_top_level_alternation<'a>(group_body: &'a str, raw: &str) -> Result<Vec<&'a str>> {
    let bytes = group_body.as_bytes();
    let mut branches = Vec::new();
    let mut depth: usize = 0;
    let mut in_class = false;
    let mut class_start = 0;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if is_closing_regex_class(bytes, i, class_start) {
                in_class = false;
            }
        } else {
            match b {
                b'[' => {
                    in_class = true;
                    class_start = i;
                }
                b'(' => depth += 1,
                b')' => {
                    depth = depth
                        .checked_sub(1)
                        .with_context(|| format!("unmatched `)` in `{raw}`"))?;
                }
                b'|' if depth == 0 => {
                    branches.push(&group_body[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    branches.push(&group_body[start..]);
    Ok(branches)
}

fn split_top_level_bool<'a>(expr: &'a str, sym: u8, kw: &str) -> Result<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut depth: usize = 0;
    let mut in_regex = false;
    let mut start = 0;
    let bytes = expr.as_bytes();
    let kw_bytes = kw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if !in_regex => in_regex = true,
            b'/' if in_regex => in_regex = false,
            b'\\' if in_regex => {
                i += 1;
            }
            b'(' if !in_regex => depth += 1,
            b')' if !in_regex => {
                depth = depth
                    .checked_sub(1)
                    .context("unmatched `)` in override filter")?;
            }
            byte if byte == sym && !in_regex && depth == 0 => {
                let part = &expr[start..i];
                if part.trim().is_empty() {
                    bail!(
                        "empty operand around `{}` in override filter `{expr}`",
                        char::from(sym)
                    );
                }
                parts.push(part);
                start = i + 1;
            }
            _ if !in_regex
                && depth == 0
                && i > 0
                && (bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b')')
                && bytes[i..].starts_with(kw_bytes)
                && i + kw_bytes.len() < bytes.len()
                && (bytes[i + kw_bytes.len()].is_ascii_whitespace()
                    || bytes[i + kw_bytes.len()] == b'(') =>
            {
                let part = &expr[start..i];
                if part.trim().is_empty() {
                    bail!("empty operand around `{kw}` in override filter `{expr}`");
                }
                parts.push(part);
                start = i + kw_bytes.len();
                i = start;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if depth != 0 || in_regex {
        bail!("unbalanced delimiters in override filter `{expr}`");
    }
    let tail = &expr[start..];
    if !parts.is_empty() && tail.trim().is_empty() {
        bail!("trailing boolean operator in override filter `{expr}`");
    }
    parts.push(tail);
    Ok(parts)
}

fn strip_outer_parens(mut s: &str) -> &str {
    while s.starts_with('(') && s.ends_with(')') {
        let bytes = s.as_bytes();
        let mut depth: usize = 0;
        let mut in_regex = false;
        let mut wraps_whole = true;
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'/' if !in_regex => in_regex = true,
                b'/' if in_regex => in_regex = false,
                b'\\' if in_regex => i += 1,
                b'(' if !in_regex => depth += 1,
                b')' if !in_regex => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && i + 1 < bytes.len() {
                        wraps_whole = false;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if !wraps_whole || depth != 0 {
            break;
        }
        s = s[1..s.len() - 1].trim();
    }
    s
}

/// Verifies that `[profile.t2]`'s `tests/` targets match `[profile.hermetic]`
/// exactly so adding or reclassifying a hermetic module or standalone binary
/// cannot drift out of T2.
fn check_t2_hermetic_parity(
    profiles: &Table,
    hermetic_set: &BTreeSet<ItTarget>,
    findings: &mut Vec<Finding>,
) {
    let Some(t2_filter) = profile_default_filter(profiles, "t2") else {
        return;
    };
    let parsed_t2 = match parse_t2_it_targets(t2_filter) {
        Ok(parsed) => parsed,
        Err(error) => {
            findings.push(Finding::new(
                "t2-hermetic-drift",
                format!("{NEXTEST_CONFIG}#profile.t2"),
                format!("could not parse [profile.t2] tests/ terms: {error:#}"),
            ));
            return;
        }
    };
    let t2_set: BTreeSet<ItTarget> = parsed_t2.into_iter().collect();
    for target in hermetic_set.difference(&t2_set) {
        findings.push(Finding::new(
            "t2-hermetic-drift",
            target.subject(),
            format!(
                "classified in [profile.hermetic] but missing from [profile.t2] in {NEXTEST_CONFIG}"
            ),
        ));
    }
    for target in t2_set.difference(hermetic_set) {
        findings.push(Finding::new(
            "t2-hermetic-drift",
            target.subject(),
            format!(
                "listed in [profile.t2] but not classified in [profile.hermetic] in {NEXTEST_CONFIG}"
            ),
        ));
    }
}

fn parse_t2_it_targets(t2_filter: &str) -> Result<Vec<ItTarget>> {
    let trimmed = t2_filter.trim();
    if trimmed == "none()" {
        return Ok(Vec::new());
    }
    let mut targets = Vec::new();
    for raw_clause in split_top_level_or(trimmed)? {
        let clause = raw_clause.trim();
        if matches!(clause, "kind(lib)" | "kind(bin)" | "kind(proc-macro)") {
            continue;
        }
        targets.extend(parse_tier_clause(clause)?);
    }
    Ok(targets)
}

/// Verifies that `[profile.smoke]`'s Journey ID alternation matches the active
/// `smoke = true` Journeys in `journeys/J-*.toml`.
fn check_smoke_profile_parity(
    profiles: &Table,
    expected: &BTreeSet<String>,
    findings: &mut Vec<Finding>,
) {
    let Some(smoke_filter) = profile_default_filter(profiles, "smoke") else {
        return;
    };
    let parsed = parse_smoke_journey_ids(smoke_filter);
    if parsed != *expected {
        let missing: Vec<&str> = expected.difference(&parsed).map(String::as_str).collect();
        let extra: Vec<&str> = parsed.difference(expected).map(String::as_str).collect();
        findings.push(Finding::new(
            "smoke-profile-drift",
            format!("{NEXTEST_CONFIG}#profile.smoke"),
            format!(
                "[profile.smoke] journey IDs drifted from active `smoke = true` journeys (missing: {missing:?}, extra: {extra:?})"
            ),
        ));
    }
}

fn parse_smoke_journey_ids(filter: &str) -> BTreeSet<String> {
    let Some((_, after)) = filter.split_once("journeys::(") else {
        return BTreeSet::new();
    };
    let Some((group, _)) = after.split_once(')') else {
        return BTreeSet::new();
    };
    group
        .split('|')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn profile_default_filter<'a>(profiles: &'a Table, name: &str) -> Option<&'a str> {
    profiles
        .get(name)
        .and_then(Value::as_table)
        .and_then(|profile| profile.get("default-filter"))
        .and_then(Value::as_str)
}

/// Extracts every top-level external `mod <ident>;` declaration from a
/// `tests/<target>/main.rs` source file via `syn::parse_file` AST traversal,
/// skipping `common` and inline `mod foo { ... }` blocks and remaining immune
/// to `//` inside string literals or comments.
pub(crate) fn parse_mod_declarations(source: &str) -> Result<BTreeSet<String>> {
    let file = syn::parse_file(source)?;
    let mut modules = BTreeSet::new();
    for item in &file.items {
        if let syn::Item::Mod(item_mod) = item
            && item_mod.content.is_none()
        {
            let name = item_mod.ident.to_string();
            if name != "common" {
                modules.insert(name);
            }
        }
    }
    Ok(modules)
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Parses a structured cost-tier nextest filterset whose clauses are either:
/// - `(binary_id(<pkg>::<target>) & test(/^(mod1|mod2|...)::/))`, or
/// - `binary_id(<pkg>::<target>)` (standalone `tests/*.rs` binary).
///
/// Clauses are joined with `|`; an empty tier is `none()`.
pub(crate) fn parse_tier_filter(expr: &str) -> Result<Vec<ItTarget>> {
    let trimmed = expr.trim();
    if trimmed == "none()" {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for raw_clause in split_top_level_or(trimmed)? {
        result.extend(parse_tier_clause(raw_clause.trim())?);
    }
    Ok(result)
}

fn parse_tier_clause(clause: &str) -> Result<Vec<ItTarget>> {
    if clause.starts_with("binary_id(") && clause.ends_with(')') && !clause.contains('&') {
        let binary_id = parse_binary_id(clause)?;
        return Ok(vec![ItTarget::StandaloneBinary { binary_id }]);
    }
    let inner = clause
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .with_context(|| {
            format!(
                "expected `binary_id(<pkg>::<target>)` or `(binary_id(<pkg>::<target>) & test(...))`, got `{clause}`"
            )
        })?
        .trim();
    if inner.starts_with("binary_id(") && inner.ends_with(')') && !inner.contains('&') {
        let binary_id = parse_binary_id(inner)?;
        return Ok(vec![ItTarget::StandaloneBinary { binary_id }]);
    }
    let (lhs, rhs) = inner.split_once('&').with_context(|| {
        format!("expected `binary_id(<pkg>::<target>) & test(...)`, got `{inner}`")
    })?;
    let binary_id = parse_binary_id(lhs.trim())?;
    let mods = parse_module_regex(rhs.trim())?;
    Ok(mods
        .into_iter()
        .map(|module| ItTarget::Module {
            binary_id: binary_id.clone(),
            module,
        })
        .collect())
}

fn split_top_level_or(expr: &str) -> Result<Vec<&str>> {
    split_top_level(expr, b'|')
}

fn split_top_level(expr: &str, sep: u8) -> Result<Vec<&str>> {
    let mut parts = Vec::new();
    let mut depth: usize = 0;
    let mut in_regex = false;
    let mut start = 0;
    let bytes = expr.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if !in_regex => in_regex = true,
            b'/' if in_regex => in_regex = false,
            b'\\' if in_regex => {
                i += 1;
            }
            b'(' if !in_regex => depth += 1,
            b')' if !in_regex => {
                depth = depth
                    .checked_sub(1)
                    .context("unmatched `)` in cost-tier filter")?;
            }
            byte if byte == sep && !in_regex && depth == 0 => {
                parts.push(&expr[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if depth != 0 || in_regex {
        bail!("unbalanced delimiters in cost-tier filter");
    }
    parts.push(&expr[start..]);
    Ok(parts)
}

fn parse_binary_id(part: &str) -> Result<String> {
    let inner = part
        .strip_prefix("binary_id(")
        .and_then(|s| s.strip_suffix(')'))
        .with_context(|| format!("expected `binary_id(<pkg>::<target>)`, got `{part}`"))?
        .trim();
    let Some((pkg, target)) = inner.split_once("::") else {
        bail!("expected `<pkg>::<target>` binary_id, got `{inner}`");
    };
    if pkg.is_empty() || target.is_empty() {
        bail!("empty package or target name in `{part}`");
    }
    Ok(inner.to_owned())
}

fn parse_module_regex(part: &str) -> Result<Vec<String>> {
    let inner = part
        .strip_prefix("test(/^")
        .and_then(|s| s.strip_suffix("::/)"))
        .with_context(|| {
            format!("expected `test(/^(mod1|mod2)::/` or `test(/^mod::/)`, got `{part}`")
        })?;
    let body = inner
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(inner);
    let mut modules = Vec::new();
    for name in body.split('|') {
        let name = name.trim();
        if !is_ident(name) {
            bail!("invalid module identifier `{name}` in `{part}`");
        }
        modules.push(name.to_owned());
    }
    Ok(modules)
}

/// Discovers every `proptest!`, `prop_state_machine!`, and `proptest_config()` /
/// `TestRunner` test across workspace crates (unit `lib`/`bin` targets and
/// non-simulation `tests/` integration targets) and emits a single nextest `-E`
/// filterset that runs 100% of workspace proptests while excluding non-proptest
/// unit tests (H6).
pub(crate) fn proptest_filter_expr(root: &Path) -> Result<String> {
    let member_dirs = discover_workspace_member_dirs(root)?;
    let mut unit_patterns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut it_patterns: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();

    for member_dir in member_dirs {
        let manifest_path = member_dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest_text = std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        let manifest: Table = toml::from_str(&manifest_text)
            .with_context(|| format!("parsing {}", manifest_path.display()))?;
        let Some(pkg_name) = manifest
            .get("package")
            .and_then(Value::as_table)
            .and_then(|pkg| pkg.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };

        let src_dir = member_dir.join("src");
        if src_dir.is_dir() {
            let mut found = BTreeSet::new();
            scan_proptest_tree(&pkg_name, &src_dir, &src_dir, false, &mut found)?;
            if !found.is_empty() {
                unit_patterns
                    .entry(pkg_name.clone())
                    .or_default()
                    .extend(found);
            }
        }

        let tests_dir = member_dir.join("tests");
        if tests_dir.is_dir() {
            let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(&tests_dir)
                .with_context(|| format!("reading {}", tests_dir.display()))?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<std::io::Result<_>>()?;
            entries.sort();
            for entry in entries {
                if entry.is_dir() {
                    let Some(target_name) = entry.file_name().and_then(OsStr::to_str) else {
                        continue;
                    };
                    if target_name == "common" || !entry.join("main.rs").is_file() {
                        continue;
                    }
                    let mut found = BTreeSet::new();
                    scan_proptest_tree(&pkg_name, &entry, &entry, true, &mut found)?;
                    if !found.is_empty() {
                        it_patterns
                            .entry((pkg_name.clone(), target_name.to_owned()))
                            .or_default()
                            .extend(found);
                    }
                } else if entry.extension().is_some_and(|ext| ext == "rs") {
                    let Some(target_name) = entry.file_stem().and_then(OsStr::to_str) else {
                        continue;
                    };
                    let source = std::fs::read_to_string(&entry)
                        .with_context(|| format!("reading {}", entry.display()))?;
                    let found = collect_proptest_patterns_in_source(&pkg_name, &source, &[]);
                    if !found.is_empty() {
                        it_patterns
                            .entry((pkg_name.clone(), target_name.to_owned()))
                            .or_default()
                            .extend(found);
                    }
                }
            }
        }
    }

    let mut clauses = Vec::new();
    for (pkg, patterns) in unit_patterns {
        let regex = join_nextest_regex(&patterns);
        clauses.push(format!(
            "(package(={pkg}) & (kind(lib) | kind(bin)) & test(/{regex}/))"
        ));
    }
    for ((pkg, target), patterns) in it_patterns {
        let regex = join_nextest_regex(&patterns);
        clauses.push(format!("(binary_id(={pkg}::{target}) & test(/{regex}/))"));
    }

    if clauses.is_empty() {
        Ok("none()".to_owned())
    } else {
        Ok(clauses.join(" | "))
    }
}

fn join_nextest_regex(patterns: &BTreeSet<String>) -> String {
    if patterns.len() == 1 {
        let only = patterns.iter().next().map_or("", String::as_str);
        format!("^{only}")
    } else {
        let body: Vec<&str> = patterns.iter().map(String::as_str).collect();
        format!("^({})", body.join("|"))
    }
}

/// Resolves workspace member directories from root `Cargo.toml` (`[workspace].members`)
/// without invoking `cargo metadata`.
fn discover_workspace_member_dirs(root: &Path) -> Result<Vec<std::path::PathBuf>> {
    let root_manifest = root.join("Cargo.toml");
    let text = std::fs::read_to_string(&root_manifest)
        .with_context(|| format!("reading {}", root_manifest.display()))?;
    let table: Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", root_manifest.display()))?;
    let members = table
        .get("workspace")
        .and_then(Value::as_table)
        .and_then(|ws| ws.get("members"))
        .and_then(Value::as_array)
        .context("root Cargo.toml has no `[workspace].members` array")?;

    let mut dirs = BTreeSet::new();
    for entry in members {
        let Some(pattern) = entry.as_str() else {
            continue;
        };
        if let Some((parent_rel, glob)) = pattern.rsplit_once('/')
            && let Some(prefix) = glob.strip_suffix('*')
        {
            let parent = root.join(parent_rel);
            if !parent.is_dir() {
                continue;
            }
            for child in std::fs::read_dir(&parent)
                .with_context(|| format!("reading {}", parent.display()))?
            {
                let path = child?.path();
                if path.is_dir()
                    && path
                        .file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| name.starts_with(prefix))
                {
                    dirs.insert(path);
                }
            }
        } else {
            let path = root.join(pattern);
            if path.is_dir() {
                dirs.insert(path);
            }
        }
    }
    Ok(dirs.into_iter().collect())
}

fn scan_proptest_tree(
    pkg_name: &str,
    base_dir: &Path,
    dir: &Path,
    skip_simulation: bool,
    out: &mut BTreeSet<String>,
) -> Result<()> {
    let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if skip_simulation
                && dir == base_dir
                && path.file_name().is_some_and(|name| name == "simulation")
            {
                continue;
            }
            scan_proptest_tree(pkg_name, base_dir, &path, skip_simulation, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            if !source.contains("proptest")
                && !source.contains("prop_state_machine")
                && !source.contains("TestRunner")
            {
                continue;
            }
            let file_mod = file_module_path(base_dir, &path);
            out.extend(collect_proptest_patterns_in_source(
                pkg_name, &source, &file_mod,
            ));
        }
    }
    Ok(())
}

fn file_module_path(base_dir: &Path, file_path: &Path) -> Vec<String> {
    let rel = file_path.strip_prefix(base_dir).unwrap_or(file_path);
    let mut parts: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(str::to_owned))
        .collect();
    if let Some(last) = parts.last_mut() {
        let stem = last.strip_suffix(".rs").unwrap_or(last.as_str()).to_owned();
        if matches!(stem.as_str(), "lib" | "main" | "mod") {
            parts.pop();
        } else {
            *last = stem;
        }
    }
    parts
}

/// Parses one Rust source file and returns regex suffixes (relative to `^`)
/// matching every proptest in the file:
/// - exact `<mod>::<fn>$` for every `fn` declared inside `proptest!` or
///   `prop_state_machine!` (falling back to `<mod>::` if a macro body has
///   non-standard syntax),
/// - exact `<mod>::<fn>$` for any `#[test]` / `#[tokio::test]` / `#[rstest]`
///   function whose body calls `proptest_config` or `TestRunner`,
/// - module prefix `<mod>::` for a module with no `proptest!`/`prop_state_machine!`
///   macro that defines a helper calling `proptest_config(` alongside `#[test]`
///   functions (excluding the canonical `proptest_config` definition itself).
pub(crate) fn collect_proptest_patterns_in_source(
    pkg_name: &str,
    source: &str,
    file_mod_path: &[String],
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(parsed) = syn::parse_file(source) else {
        return out;
    };
    let mut mod_stack: Vec<String> = file_mod_path.to_vec();
    collect_proptest_items(pkg_name, &parsed.items, &mut mod_stack, &mut out);
    out
}

fn collect_proptest_items(
    pkg_name: &str,
    items: &[syn::Item],
    mod_stack: &mut Vec<String>,
    out: &mut BTreeSet<String>,
) {
    let mut has_proptest_macro = false;
    let mut has_helper_proptest_config = false;
    let mut plain_test_fns: Vec<String> = Vec::new();

    for item in items {
        match item {
            syn::Item::Mod(item_mod) => {
                if let Some((_, sub_items)) = &item_mod.content {
                    mod_stack.push(item_mod.ident.to_string());
                    collect_proptest_items(pkg_name, sub_items, mod_stack, out);
                    mod_stack.pop();
                }
            }
            syn::Item::Macro(item_macro) => {
                let is_proptest_macro = item_macro.mac.path.segments.last().is_some_and(|seg| {
                    seg.ident == "proptest" || seg.ident == "prop_state_machine"
                });
                if !is_proptest_macro {
                    continue;
                }
                has_proptest_macro = true;
                match rust_source::parse_proptest_functions(item_macro.mac.tokens.clone()) {
                    Ok(functions) if !functions.is_empty() => {
                        for func in functions {
                            let fn_name = func.sig.ident.to_string();
                            out.insert(format_exact_test_pattern(mod_stack, &fn_name));
                        }
                    }
                    _ => {
                        if let Some(prefix) = format_module_prefix(mod_stack) {
                            out.insert(prefix);
                        }
                    }
                }
            }
            syn::Item::Fn(item_fn) => {
                let fn_name = item_fn.sig.ident.to_string();
                let is_test = has_test_attribute(&item_fn.attrs);
                let calls_proptest_runner = block_calls_proptest_runner(&item_fn.block);
                if is_test {
                    if calls_proptest_runner {
                        // Exclude unit tests of `proptest_config` itself in
                        // `goodfetch-test-support/src/runtime.rs`.
                        let is_config_unit_test = pkg_name == "goodfetch-test-support"
                            && mod_stack.first().is_some_and(|first| first == "runtime");
                        if !is_config_unit_test {
                            out.insert(format_exact_test_pattern(mod_stack, &fn_name));
                        }
                    } else {
                        plain_test_fns.push(fn_name);
                    }
                } else if calls_proptest_runner
                    && fn_name != "proptest_config"
                    && fn_name != "proptest_config_for"
                {
                    has_helper_proptest_config = true;
                }
            }
            _ => {}
        }
    }

    if has_helper_proptest_config && !has_proptest_macro && !plain_test_fns.is_empty() {
        if let Some(prefix) = format_module_prefix(mod_stack) {
            out.insert(prefix);
        } else {
            for fn_name in plain_test_fns {
                out.insert(format!("{fn_name}$"));
            }
        }
    }
}

fn has_test_attribute(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "test" || seg.ident == "rstest")
    })
}

fn block_calls_proptest_runner(block: &syn::Block) -> bool {
    struct ProptestCallFinder {
        found: bool,
    }
    impl<'ast> syn::visit::Visit<'ast> for ProptestCallFinder {
        fn visit_path(&mut self, path: &'ast syn::Path) {
            if self.found {
                return;
            }
            if path
                .segments
                .iter()
                .any(|seg| seg.ident == "TestRunner" || seg.ident == "proptest_config")
            {
                self.found = true;
                return;
            }
            syn::visit::visit_path(self, path);
        }
    }
    let mut finder = ProptestCallFinder { found: false };
    syn::visit::visit_block(&mut finder, block);
    finder.found
}

fn format_exact_test_pattern(mod_stack: &[String], fn_name: &str) -> String {
    if mod_stack.is_empty() {
        format!("{fn_name}$")
    } else {
        format!("{}::{fn_name}$", mod_stack.join("::"))
    }
}

fn format_module_prefix(mod_stack: &[String]) -> Option<String> {
    if mod_stack.is_empty() {
        None
    } else {
        Some(format!("{}::", mod_stack.join("::")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_modules() -> BTreeSet<ItTarget> {
        BTreeSet::from([
            ItTarget::Module {
                binary_id: "crate-a::it".to_owned(),
                module: "alpha".to_owned(),
            },
            ItTarget::Module {
                binary_id: "crate-a::it".to_owned(),
                module: "beta".to_owned(),
            },
            ItTarget::Module {
                binary_id: "crate-b::it".to_owned(),
                module: "chrome".to_owned(),
            },
            ItTarget::Module {
                binary_id: "crate-b::it".to_owned(),
                module: "pg".to_owned(),
            },
            ItTarget::Module {
                binary_id: "crate-b::it".to_owned(),
                module: "soak".to_owned(),
            },
        ])
    }

    fn valid_nextest_toml() -> &'static str {
        r#"
[profile.hermetic]
default-filter = "(binary_id(crate-a::it) & test(/^(alpha|beta)::/))"

[profile.browser]
default-filter = "(binary_id(crate-b::it) & test(/^chrome::/))"

[profile.container]
default-filter = "(binary_id(crate-b::it) & test(/^pg::/))"

[profile.heavy]
default-filter = "(binary_id(crate-b::it) & test(/^soak::/))"

[profile.t2]
default-filter = "kind(lib) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))"

[profile.smoke]
default-filter = "test(/^journeys::j001::/)"

[profile.t3]
default-filter = "all()"
"#
    }

    #[test]
    fn valid_complete_classification_passes() {
        let findings = check_workspace(valid_nextest_toml(), &sample_modules()).unwrap();
        assert!(
            findings.is_empty(),
            "unexpected findings: {:?}",
            findings
                .iter()
                .map(|f| (&f.kind, &f.subject))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unclassified_module_produces_finding() {
        let mut modules = sample_modules();
        modules.insert(ItTarget::Module {
            binary_id: "crate-a::it".to_owned(),
            module: "untagged_new_mod".to_owned(),
        });
        let findings = check_workspace(valid_nextest_toml(), &modules).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "unclassified-it-module");
        assert_eq!(findings[0].subject, "crate-a::it::untagged_new_mod");
    }

    #[test]
    fn standalone_binaries_classify_and_detect_drift_overlap_and_missing() {
        let mut targets = sample_modules();
        targets.insert(ItTarget::StandaloneBinary {
            binary_id: "crate-c::it".to_owned(),
        });
        targets.insert(ItTarget::StandaloneBinary {
            binary_id: "crate-d::usl_sweep".to_owned(),
        });

        // Unclassified standalone binaries fail.
        let missing = check_workspace(valid_nextest_toml(), &targets).unwrap();
        let subjects: Vec<(&str, &str)> = missing
            .iter()
            .map(|f| (f.kind, f.subject.as_str()))
            .collect();
        assert_eq!(
            subjects,
            vec![
                ("unclassified-it-module", "crate-c::it"),
                ("unclassified-it-module", "crate-d::usl_sweep"),
            ]
        );

        // Classifying both in hermetic/heavy + t2 passes cleanly.
        let valid = valid_nextest_toml()
            .replace(
                r#"[profile.hermetic]
default-filter = "(binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
                r#"[profile.hermetic]
default-filter = "binary_id(crate-c::it) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
            )
            .replace(
                r#"[profile.heavy]
default-filter = "(binary_id(crate-b::it) & test(/^soak::/))""#,
                r#"[profile.heavy]
default-filter = "(binary_id(crate-b::it) & test(/^soak::/)) | binary_id(crate-d::usl_sweep)""#,
            )
            .replace(
                r#"[profile.t2]
default-filter = "kind(lib) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
                r#"[profile.t2]
default-filter = "kind(lib) | binary_id(crate-c::it) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
            );
        let findings = check_workspace(&valid, &targets).unwrap();
        assert!(
            findings.is_empty(),
            "unexpected findings: {:?}",
            findings
                .iter()
                .map(|f| (f.kind, &f.subject))
                .collect::<Vec<_>>()
        );

        // Dropping standalone binary from t2 fails with t2-hermetic-drift.
        let drifted = valid.replace(" | binary_id(crate-c::it)", "");
        let drift_findings = check_workspace(&drifted, &targets).unwrap();
        assert!(
            drift_findings
                .iter()
                .any(|f| f.kind == "t2-hermetic-drift" && f.subject == "crate-c::it"),
            "{:?}",
            drift_findings
                .iter()
                .map(|f| (f.kind, &f.subject))
                .collect::<Vec<_>>()
        );

        // Overlapping standalone binary across tiers fails.
        let overlapped = valid.replace(
            "binary_id(crate-d::usl_sweep)",
            "binary_id(crate-d::usl_sweep) | binary_id(crate-c::it)",
        );
        let overlap_findings = check_workspace(&overlapped, &targets).unwrap();
        assert!(
            overlap_findings
                .iter()
                .any(|f| f.kind == "overlapping-it-module" && f.subject == "crate-c::it"),
            "{:?}",
            overlap_findings
                .iter()
                .map(|f| (f.kind, &f.subject))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn overlapping_module_across_tiers_produces_finding() {
        let toml = valid_nextest_toml().replace(
            "(binary_id(crate-b::it) & test(/^chrome::/))",
            "(binary_id(crate-b::it) & test(/^chrome::/)) | (binary_id(crate-a::it) & test(/^alpha::/))",
        );
        let findings = check_workspace(&toml, &sample_modules()).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f.kind == "overlapping-it-module" && f.subject == "crate-a::it::alpha"),
            "expected overlapping finding, got {:?}",
            findings
                .iter()
                .map(|f| (&f.kind, &f.subject))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unknown_module_in_filter_produces_finding() {
        let toml = valid_nextest_toml().replace("alpha|beta", "alpha|beta|ghost");
        let findings = check_workspace(&toml, &sample_modules()).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "unknown-it-module");
        assert_eq!(findings[0].subject, "crate-a::it::ghost");
    }

    #[test]
    fn parses_mod_declarations_with_visibility_and_comments() {
        let src = r#"
// mod commented_out;
/* mod block_commented; */
fn url_helper() -> &'static str { "https://example.com/" }
mod alpha;
pub mod beta;
#[cfg(tokio_unstable)]
pub(crate) mod gamma;
mod inline {
    mod nested;
}
"#;
        let mods = parse_mod_declarations(src).unwrap();
        assert_eq!(
            mods,
            BTreeSet::from(["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()])
        );
    }

    #[test]
    fn standalone_test_with_helper_mod_and_top_level_test_requires_whole_binary_classification() {
        let targets = BTreeSet::from([ItTarget::StandaloneBinary {
            binary_id: "crate-e::solo".to_owned(),
        }]);
        let nextest_module_only = r#"
[profile.hermetic]
default-filter = "(binary_id(crate-e::solo) & test(/^helper::/))"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(crate-e::solo) & test(/^helper::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
        let findings = check_workspace(nextest_module_only, &targets).unwrap();
        let kinds: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.kind, f.subject.as_str()))
            .collect();
        assert!(
            kinds.contains(&("unclassified-it-module", "crate-e::solo")),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&("unknown-it-module", "crate-e::solo::helper")),
            "{kinds:?}"
        );
    }

    #[test]
    fn t2_profile_drift_from_hermetic_produces_finding() {
        let toml = valid_nextest_toml().replace(
            "kind(lib) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))",
            "kind(lib) | (binary_id(crate-a::it) & test(/^alpha::/))",
        );
        let findings = check_workspace(&toml, &sample_modules()).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f.kind == "t2-hermetic-drift" && f.subject == "crate-a::it::beta"),
            "expected t2-hermetic-drift for missing beta, got {:?}",
            findings
                .iter()
                .map(|f| (&f.kind, &f.subject))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn smoke_profile_drift_from_journeys_produces_finding() {
        let expected = BTreeSet::from(["j001".to_owned(), "j002".to_owned()]);
        let findings =
            check_workspace_with_smoke(valid_nextest_toml(), &sample_modules(), Some(&expected))
                .unwrap();
        assert!(
            findings.iter().any(|f| f.kind == "smoke-profile-drift"),
            "expected smoke-profile-drift, got {:?}",
            findings
                .iter()
                .map(|f| (&f.kind, &f.subject))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn vitest_cost_tag_check_passes_valid_unit_and_non_unit_tests() {
        let allowed = BTreeSet::from([
            "hermetic".to_owned(),
            "browser".to_owned(),
            "container".to_owned(),
            "registry".to_owned(),
            "attached".to_owned(),
        ]);
        let tests = vec![
            VitestListedTest {
                name: "unit test without cost tag".to_owned(),
                file: "sdks/typescript/collie/src/collie.test.ts".to_owned(),
                project: Some("unit".to_owned()),
                tags: vec![],
            },
            VitestListedTest {
                name: "hermetic integration".to_owned(),
                file: "sdks/typescript/collie/tests/attached.test.ts".to_owned(),
                project: Some("integration".to_owned()),
                tags: vec!["hermetic".to_owned(), "attached".to_owned()],
            },
            VitestListedTest {
                name: "browser component".to_owned(),
                file: "test-support/typescript/tests/browser-state.test.tsx".to_owned(),
                project: Some("component (chromium)".to_owned()),
                tags: vec!["browser".to_owned()],
            },
            VitestListedTest {
                name: "container test".to_owned(),
                file: "test-support/typescript/tests/integrations.test.ts".to_owned(),
                project: Some("integration".to_owned()),
                tags: vec!["container".to_owned()],
            },
            VitestListedTest {
                name: "registry install test".to_owned(),
                file: "sdks/typescript/collie/tests/install.install.test.ts".to_owned(),
                project: Some("install".to_owned()),
                tags: vec!["registry".to_owned()],
            },
        ];
        let findings = check_vitest_tests(&tests, Some(&allowed), &[]);
        assert!(
            findings.is_empty(),
            "unexpected findings: {:?}",
            findings
                .iter()
                .map(|f| (f.kind, &f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn vitest_cost_tag_check_rejects_missing_conflicting_and_undeclared_tags() {
        let allowed = BTreeSet::from([
            "hermetic".to_owned(),
            "browser".to_owned(),
            "container".to_owned(),
            "registry".to_owned(),
        ]);
        let tests = vec![
            VitestListedTest {
                name: "untagged non-unit".to_owned(),
                file: "sdks/typescript/collie/tests/missing.test.ts".to_owned(),
                project: Some("integration".to_owned()),
                tags: vec![],
            },
            VitestListedTest {
                name: "conflicting tags".to_owned(),
                file: "integrations/collie/core/tests/n8n-integration.test.ts".to_owned(),
                project: Some("integration".to_owned()),
                tags: vec!["hermetic".to_owned(), "container".to_owned()],
            },
            VitestListedTest {
                name: "unknown tag".to_owned(),
                file: "sdks/typescript/collie/tests/unknown.test.ts".to_owned(),
                project: Some("integration".to_owned()),
                tags: vec!["hermetic".to_owned(), "nonexistent-tier".to_owned()],
            },
        ];
        let findings = check_vitest_tests(
            &tests,
            Some(&allowed),
            &["foo.test.ts: The tag \"bogus\" is not defined in the configuration.".to_owned()],
        );
        let kinds: Vec<&str> = findings.iter().map(|f| f.kind).collect();
        assert!(kinds.contains(&"missing-vitest-cost-tag"), "{kinds:?}");
        assert!(kinds.contains(&"conflicting-vitest-cost-tags"), "{kinds:?}");
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == "undeclared-vitest-tag")
                .count(),
            2,
            "{kinds:?}"
        );
    }

    #[test]
    fn vitest_tags_filter_builds_native_tag_expressions() {
        assert_eq!(CostTier::vitest_tags_filter(&[]), None);
        assert_eq!(
            CostTier::vitest_tags_filter(&[CostTier::Hermetic]).as_deref(),
            Some("!browser && !container && !registry")
        );
        assert_eq!(
            CostTier::vitest_tags_filter(&[CostTier::Browser]).as_deref(),
            Some("browser")
        );
        assert_eq!(
            CostTier::vitest_tags_filter(&[CostTier::Container, CostTier::Registry]).as_deref(),
            Some("container || registry")
        );
        assert_eq!(
            CostTier::vitest_tags_filter(&[CostTier::Hermetic, CostTier::Browser]).as_deref(),
            Some("!container && !registry")
        );
        assert_eq!(
            CostTier::vitest_tags_filter(&[
                CostTier::Hermetic,
                CostTier::Browser,
                CostTier::Container,
                CostTier::Registry
            ]),
            None
        );
    }

    #[test]
    fn parses_doctest_crates_from_test_just() {
        let snippet = r"
# Comment mentioning doctest_crates=(...) must be ignored.
_test-doctests *packages:
    #!/usr/bin/env bash
    doctest_crates=(goodfetch-collie goodfetch-foxhound)
";
        assert_eq!(
            parse_doctest_crates(snippet),
            Some(BTreeSet::from([
                "goodfetch-collie".to_owned(),
                "goodfetch-foxhound".to_owned()
            ]))
        );
        assert_eq!(
            parse_doctest_crates("doctest_crates=()"),
            Some(BTreeSet::new())
        );
        assert_eq!(
            parse_doctest_crates("# doctest_crates=(only-comment)"),
            None
        );
        assert_eq!(parse_doctest_crates("no_allowlist_here"), None);
    }

    #[test]
    fn detects_rust_doctest_triggers_and_ignores_non_rust_fences() {
        // Bare fence -> Rust doctest.
        assert_eq!(
            source_doctest_trigger("/// ```\n/// let x = 1;\n/// ```\npub fn a() {}\n"),
            Some("Rust fenced doc block")
        );
        // Rustdoc attribute fences -> Rust doctest.
        assert_eq!(
            source_doctest_trigger("/// ```no_run,edition2024\n/// fn main() {}\n/// ```\n"),
            Some("Rust fenced doc block")
        );
        // Non-Rust fence (even with indented body) -> NOT a Rust doctest.
        assert_eq!(
            source_doctest_trigger(
                "/// ```text\n///\n///     not rust code\n/// ```\npub fn b() {}\n"
            ),
            None
        );
        assert_eq!(
            source_doctest_trigger("/// ```bash\n/// echo hi\n/// ```\npub fn c() {}\n"),
            None
        );
        // Indented doc block after blank line -> Rust doctest.
        assert_eq!(
            source_doctest_trigger("/// Example:\n///\n///     let x = 1;\npub fn d() {}\n"),
            Some("indented doc code block")
        );
        // List continuation is not an indented code block.
        assert_eq!(
            source_doctest_trigger(
                "/// - item one\n///\n///   continued paragraph\npub fn e() {}\n"
            ),
            None
        );
        // #[cfg(doctest)] -> Rust doctest.
        assert_eq!(
            source_doctest_trigger("#[cfg(doctest)]\nfn hidden_doc() {}\n"),
            Some("#[cfg(doctest)]")
        );
        // #![doc = include_str!(...)] -> Rust doctest.
        assert_eq!(
            source_doctest_trigger("#![doc = include_str!(\"../README.md\")]\n"),
            Some("#[doc = include_str!(...)]")
        );
        // Regular 4-slash comment with fence is not a doc comment.
        assert_eq!(
            source_doctest_trigger("//// ```\n//// let x = 1;\n//// ```\n"),
            None
        );
    }

    #[test]
    fn doctest_attr_detection_is_comment_and_string_literal_safe() {
        // `//` inside a string literal on the same line must not hide attributes.
        assert_eq!(
            source_doctest_trigger(
                r#"const URL: &str = "https://example.com"; #[cfg(doctest)] fn hidden() {}"#,
            ),
            Some("#[cfg(doctest)]")
        );
        assert_eq!(
            source_doctest_trigger(
                r#"const URL: &str = "https://example.com"; #[doc = include_str!("README.md")] pub fn documented() {}"#,
            ),
            Some("#[doc = include_str!(...)]")
        );
        assert_eq!(
            source_doctest_trigger("#[cfg(all(doctest, unix))]\nfn unix_doctest() {}\n"),
            Some("#[cfg(doctest)]")
        );
        // `cfg(not(doctest))` excludes doctests rather than adding them.
        assert_eq!(
            source_doctest_trigger("#[cfg(not(doctest))]\npub fn runtime_only() {}\n"),
            None
        );
        // Attributes inside line comments, block comments, or string literals must be ignored.
        assert_eq!(
            source_doctest_trigger(
                r##"
// #[cfg(doctest)]
/* #[cfg(doctest)] #[doc = include_str!("README.md")] */
const SAMPLE: &str = "#[cfg(doctest)] #[doc = include_str!(\"README.md\")]";
pub fn plain() {}
"##,
            ),
            None
        );
        // Attributes inside macro bodies are still discovered.
        assert_eq!(
            source_doctest_trigger(
                r"
cfg_if::cfg_if! {
    #[cfg(doctest)]
    fn macro_hidden() {}
}
",
            ),
            Some("#[cfg(doctest)]")
        );
    }

    #[test]
    fn hermetic_disjointness_passes_when_non_hermetic_groups_target_non_hermetic_tiers() {
        let clean = format!(
            "{}\n{}",
            valid_nextest_toml(),
            r#"
[[profile.default.overrides]]
filter = """
(binary_id(crate-b::it) & test(/^pg::/))
| (binary_id(crate-b::it) & test(/^soak::sub_container::/))
"""
test-group = "podman-containers"

[[profile.default.overrides]]
filter = "binary_id(crate-b::it) & (test(/^chrome::case_one$/) | test(/^chrome::case_two_/))"
test-group = "browser-fleet"
"#
        );
        let clean_findings = check_workspace(&clean, &sample_modules()).unwrap();
        assert!(
            clean_findings.is_empty(),
            "unexpected findings: {:?}",
            clean_findings
                .iter()
                .map(|f| (f.kind, &f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn hermetic_disjointness_rejects_podman_browser_fleet_and_malformed_overrides() {
        // Hermetic module inside `podman-containers` fails.
        let container_overlap = format!(
            "{}\n{}",
            valid_nextest_toml(),
            r#"
[[profile.default.overrides]]
filter = "(binary_id(crate-a::it) & test(/^alpha::/))"
test-group = "podman-containers"
"#
        );
        let container_findings = check_workspace(&container_overlap, &sample_modules()).unwrap();
        assert_eq!(container_findings.len(), 1);
        assert_eq!(
            container_findings[0].kind,
            "hermetic-non-hermetic-group-overlap"
        );
        assert_eq!(container_findings[0].subject, "crate-a::it::alpha");

        // Hermetic module inside compound `browser-fleet` filter fails.
        let browser_overlap = format!(
            "{}\n{}",
            valid_nextest_toml(),
            r#"
[[profile.default.overrides]]
filter = "binary_id(crate-a::it) & (test(/^beta::chromium_case$/) | test(/^chrome::other_/))"
test-group = "browser-fleet"
"#
        );
        let browser_findings = check_workspace(&browser_overlap, &sample_modules()).unwrap();
        assert_eq!(browser_findings.len(), 1);
        assert_eq!(
            browser_findings[0].kind,
            "hermetic-non-hermetic-group-overlap"
        );
        assert_eq!(browser_findings[0].subject, "crate-a::it::beta");

        // Standalone hermetic binary inside `podman-containers` fails.
        let mut with_solo = sample_modules();
        with_solo.insert(ItTarget::StandaloneBinary {
            binary_id: "crate-s::it".to_owned(),
        });
        let solo_overlap = format!(
            "{}\n{}",
            valid_nextest_toml()
                .replace(
                    r#"[profile.hermetic]
default-filter = "(binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
                    r#"[profile.hermetic]
default-filter = "binary_id(crate-s::it) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
                )
                .replace(
                    r#"[profile.t2]
default-filter = "kind(lib) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
                    r#"[profile.t2]
default-filter = "kind(lib) | binary_id(crate-s::it) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))""#,
                ),
            r#"
[[profile.default.overrides]]
filter = "binary_id(crate-s::it)"
test-group = "podman-containers"
"#
        );
        let solo_findings = check_workspace(&solo_overlap, &with_solo).unwrap();
        assert_eq!(solo_findings.len(), 1);
        assert_eq!(solo_findings[0].kind, "hermetic-non-hermetic-group-overlap");
        assert_eq!(solo_findings[0].subject, "crate-s::it");

        // Unparsable non-hermetic group override filter fails closed.
        let malformed = format!(
            "{}\n{}",
            valid_nextest_toml(),
            r#"
[[profile.default.overrides]]
filter = "test(/unanchored/)"
test-group = "podman-containers"
"#
        );
        let malformed_findings = check_workspace(&malformed, &sample_modules()).unwrap();
        assert_eq!(malformed_findings.len(), 1);
        assert_eq!(malformed_findings[0].kind, "invalid-override-filter");
    }

    #[test]
    fn hermetic_disjointness_handles_compound_filters_and_nested_regex_groups() {
        let cases: &[(&str, &[&str])] = &[
            (
                "(binary_id(crate-a::it) | binary_id(crate-b::it)) & test(/^alpha::/)",
                &["crate-a::it::alpha"],
            ),
            (
                "binary_id(crate-a::it) or binary_id(crate-b::it)",
                &["crate-a::it::alpha", "crate-a::it::beta"],
            ),
            (
                "(package(crate-a) | package(crate-b)) & test(/^alpha::/)",
                &["crate-a::it::alpha"],
            ),
            (
                "(kind(test) & binary_id(crate-a::it)) & test(/^alpha::/)",
                &["crate-a::it::alpha"],
            ),
            (
                "kind(test) and binary_id(crate-a::it)",
                &["crate-a::it::alpha", "crate-a::it::beta"],
            ),
            (
                "binary_id(crate-a::it) & (test(/^alpha::/) or test(/^beta::/))",
                &["crate-a::it::alpha", "crate-a::it::beta"],
            ),
            (
                "binary_id(crate-a::it) & test(/^(chrome::(a|b)|alpha::c)/)",
                &["crate-a::it::alpha"],
            ),
            (
                "binary_id(crate-a::it) & test(/^(pg::(a|b)|alpha::c)/)",
                &["crate-a::it::alpha"],
            ),
            (
                "binary_id(crate-a::it) & test(/^(pg::tests::(a|b)|alpha::tests)::/)",
                &["crate-a::it::alpha"],
            ),
        ];

        for (filter, expected_subjects) in cases {
            let toml = format!(
                "{}\n[[profile.default.overrides]]\nfilter = {filter:?}\ntest-group = \"podman-containers\"\n",
                valid_nextest_toml()
            );
            let findings = check_workspace(&toml, &sample_modules()).unwrap();
            let got: Vec<(&str, &str)> = findings
                .iter()
                .map(|f| (f.kind, f.subject.as_str()))
                .collect();
            let want: Vec<(&str, &str)> = expected_subjects
                .iter()
                .map(|subj| ("hermetic-non-hermetic-group-overlap", *subj))
                .collect();
            assert_eq!(got, want, "filter `{filter}` produced unexpected findings");
        }
    }

    #[test]
    fn hermetic_disjointness_fails_closed_on_unsupported_override_syntax() {
        let unsupported_filters = [
            // Unscoped / partially unscoped overrides (cannot prove StandaloneBinary disjointness).
            "kind(test) & test(/^windows_release::/)",
            "(kind(test) | binary_id(crate-a::it)) & test(/^alpha::/)",
            "kind(test)",
            // Non-test kind inside non-hermetic group.
            "kind(lib) & binary_id(crate-a::it)",
            // Duplicate / conflicting scope predicates in a single conjunction.
            "binary_id(crate-a::it) & binary_id(crate-b::it)",
            "package(crate-a) & package(crate-b)",
            "binary_id(crate-a::it) & package(crate-a)",
            // Post-group suffixes and missing `::` boundaries.
            "binary_id(crate-a::it) & test(/^(bridge|cloud)_sink::/)",
            "binary_id(crate-a::it) & test(/^(bridge|file)_sink::/)",
            "binary_id(crate-a::it) & test(/^(politeness|bridge)/)",
            "binary_id(crate-a::it) & test(/^(alpha::a|beta::b)?/)",
            // Unanchored top-level regex alternation and unescaped `/` in regex body.
            "binary_id(crate-a::it) & test(/^pg::a|alpha::b/)",
            "binary_id(crate-a::it) & test(/^alpha::/extra/)",
            "binary_id(crate-a::it) & test(/^alpha::/a/b/)",
            // Nextest matcher syntax (/regex/, * glob, ~substr) in binary_id/package.
            "binary_id(/crate-a::it/) & test(/^alpha::/)",
            "binary_id(crate-*::it) & test(/^alpha::/)",
            "binary_id(~crate-a::it) & test(/^alpha::/)",
            "package(/crate-a/) & test(/^alpha::/)",
            "package(crate-*) & test(/^alpha::/)",
            "package(~crate-a) & test(/^alpha::/)",
            // Unsupported negation / set-difference operators.
            "binary_id(crate-a::it) & not test(/^alpha::/)",
        ];

        for filter in unsupported_filters {
            let toml = format!(
                "{}\n[[profile.default.overrides]]\nfilter = {filter:?}\ntest-group = \"podman-containers\"\n",
                valid_nextest_toml()
            );
            let findings = check_workspace(&toml, &sample_modules()).unwrap();
            assert_eq!(
                findings.len(),
                1,
                "filter `{filter}` must fail closed with exactly one invalid-override-filter finding, got: {:?}",
                findings
                    .iter()
                    .map(|f| (f.kind, &f.subject, &f.message))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                findings[0].kind, "invalid-override-filter",
                "filter `{filter}` produced wrong finding kind"
            );
        }
    }

    #[test]
    fn t2_profile_rejects_kind_test_clauses_as_drift() {
        let toml = valid_nextest_toml().replace(
            "kind(lib) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))",
            "kind(lib) | kind(test) | (binary_id(crate-a::it) & test(/^(alpha|beta)::/))",
        );
        let findings = check_workspace(&toml, &sample_modules()).unwrap();
        assert!(
            findings.iter().any(|f| f.kind == "t2-hermetic-drift"),
            "expected t2-hermetic-drift when [profile.t2] contains kind(test), got {:?}",
            findings
                .iter()
                .map(|f| (f.kind, &f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn doctest_attr_detection_handles_edition_2024_cfg_attr_and_negated_doctest() {
        // Edition 2024 `unsafe(...)` inside `#[cfg_attr(doctest, ...)]` still triggers.
        assert_eq!(
            source_doctest_trigger("#[cfg_attr(doctest, unsafe(no_mangle))]\npub fn f() {}\n"),
            Some("#[cfg(doctest)]")
        );
        // `#[cfg_attr(not(doctest), doc = include_str!(...))]` is excluded during doctests.
        assert_eq!(
            source_doctest_trigger(
                "#[cfg_attr(not(doctest), doc = include_str!(\"README.md\"))]\npub fn f() {}\n"
            ),
            None
        );
        // Non-negated `cfg_attr` with `doc = include_str!(...)` still triggers.
        assert_eq!(
            source_doctest_trigger(
                "#[cfg_attr(unix, doc = include_str!(\"README.md\"))]\npub fn f() {}\n"
            ),
            Some("#[doc = include_str!(...)]")
        );
        // `stringify!` macro arguments are string literals, not active attributes.
        assert_eq!(
            source_doctest_trigger("const SAMPLE: &str = stringify!(#[cfg(doctest)]);\n"),
            None
        );
    }

    #[test]
    fn discover_workspace_it_modules_covers_all_cargo_metadata_test_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let it_main = root.join("proving-ground/tests/it/main.rs");
        std::fs::create_dir_all(it_main.parent().unwrap()).unwrap();
        std::fs::write(&it_main, "mod dns;\nmod common;\npub mod routes;\n").unwrap();

        let inline_main = root.join("tools/tests/inline_only/main.rs");
        std::fs::create_dir_all(inline_main.parent().unwrap()).unwrap();
        std::fs::write(&inline_main, "#[test]\nfn inline_case() {}\n").unwrap();

        let standalone = root.join("crates/goodfetch-sandbox/tests/it.rs");
        std::fs::create_dir_all(standalone.parent().unwrap()).unwrap();
        std::fs::write(&standalone, "#[test]\nfn seccomp_probe() {}\n").unwrap();

        let custom_path = root.join("bench/integration/custom_suite.rs");
        std::fs::create_dir_all(custom_path.parent().unwrap()).unwrap();
        std::fs::write(&custom_path, "#[test]\nfn bench_case() {}\n").unwrap();

        let lib_src = root.join("bench/src/lib.rs");
        std::fs::create_dir_all(lib_src.parent().unwrap()).unwrap();
        std::fs::write(&lib_src, "").unwrap();

        let packages_json = serde_json::json!([
            {
                "name": "goodfetch-proving-ground",
                "manifest_path": root.join("proving-ground/Cargo.toml"),
                "dependencies": [],
                "targets": [
                    { "name": "it", "kind": ["test"], "src_path": it_main }
                ]
            },
            {
                "name": "goodfetch-sandbox",
                "manifest_path": root.join("crates/goodfetch-sandbox/Cargo.toml"),
                "dependencies": [],
                "targets": [
                    { "name": "it", "kind": ["test"], "src_path": standalone }
                ]
            },
            {
                "name": "goodfetch-bench",
                "manifest_path": root.join("bench/Cargo.toml"),
                "dependencies": [],
                "targets": [
                    { "name": "goodfetch_bench", "kind": ["lib"], "src_path": lib_src },
                    { "name": "custom_suite", "kind": ["test"], "src_path": custom_path }
                ]
            },
            {
                "name": "goodfetch-tools",
                "manifest_path": root.join("tools/Cargo.toml"),
                "dependencies": [],
                "targets": [
                    { "name": "inline_only", "kind": ["test"], "src_path": inline_main }
                ]
            }
        ]);
        let packages: Vec<metadata::Package> = serde_json::from_value(packages_json).unwrap();
        let discovered = discover_workspace_it_modules(&packages).unwrap();

        assert_eq!(
            discovered,
            BTreeSet::from([
                ItTarget::StandaloneBinary {
                    binary_id: "goodfetch-bench::custom_suite".to_owned(),
                },
                ItTarget::Module {
                    binary_id: "goodfetch-proving-ground::it".to_owned(),
                    module: "dns".to_owned(),
                },
                ItTarget::Module {
                    binary_id: "goodfetch-proving-ground::it".to_owned(),
                    module: "routes".to_owned(),
                },
                ItTarget::StandaloneBinary {
                    binary_id: "goodfetch-sandbox::it".to_owned(),
                },
                ItTarget::StandaloneBinary {
                    binary_id: "goodfetch-tools::inline_only".to_owned(),
                },
            ])
        );
    }

    #[test]
    fn collects_proptest_and_prop_state_machine_and_direct_runner_patterns() {
        let src = r"
#[cfg(test)]
mod tests {
    #[test]
    fn plain_unit_test() {
        assert_eq!(1 + 1, 2);
    }

    #[test]
    fn direct_runner_test() {
        let _cfg = goodfetch_test_support::proptest_config();
    }

    proptest! {
        #![proptest_config(goodfetch_test_support::proptest_config())]

        #[test]
        fn prop_roundtrip(x in 0u32..10) {
            let _ = x;
        }
    }

    prop_state_machine! {
        #![proptest_config(goodfetch_test_support::proptest_config())]

        #[test]
        fn prop_machine(sequential 1..20 => Model);
    }
}
";
        let patterns = collect_proptest_patterns_in_source(
            "example-crate",
            src,
            &["alpha".to_owned(), "beta".to_owned()],
        );
        assert_eq!(
            patterns,
            BTreeSet::from([
                "alpha::beta::tests::direct_runner_test$".to_owned(),
                "alpha::beta::tests::prop_machine$".to_owned(),
                "alpha::beta::tests::prop_roundtrip$".to_owned(),
            ])
        );

        // Module with a helper calling `proptest_config()` and no `proptest!` macro
        // matches the module prefix so all its tests run.
        let helper_src = r"
fn config() -> Config {
    Config { ..proptest_config() }
}

#[test]
fn fuzz_case() {
    let _ = config();
}
";
        let helper_patterns = collect_proptest_patterns_in_source(
            "example-crate",
            helper_src,
            &["protocol_fuzz".to_owned(), "tests".to_owned()],
        );
        assert_eq!(
            helper_patterns,
            BTreeSet::from(["protocol_fuzz::tests::".to_owned()])
        );

        // `runtime` direct-runner exclusion is scoped strictly to `goodfetch-test-support`.
        let runtime_src = r"
#[test]
fn config_or_runner_test() {
    let _ = proptest_config();
}
";
        assert!(
            collect_proptest_patterns_in_source(
                "goodfetch-test-support",
                runtime_src,
                &["runtime".to_owned()],
            )
            .is_empty()
        );
        assert_eq!(
            collect_proptest_patterns_in_source(
                "goodfetch-engine",
                runtime_src,
                &["runtime".to_owned()],
            ),
            BTreeSet::from(["runtime::config_or_runner_test$".to_owned()])
        );
    }

    #[test]
    fn cost_tier_rejects_proptest_while_print_filter_kind_accepts_it() {
        use clap::ValueEnum as _;
        assert!(CostTier::from_str("proptest", true).is_err());
        assert_eq!(
            PrintFilterKind::from_str("proptest", true),
            Ok(PrintFilterKind::Proptest)
        );
    }

    #[test]
    fn proptest_filter_covers_workspace_proptests_and_excludes_non_proptest_unit_tests() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask lives under workspace root");
        let expr = print_filter_expr(root, PrintFilterKind::Proptest).unwrap();
        assert_ne!(expr, "none()");
        // Representative unit proptests (`proptest!` and `prop_state_machine!`).
        assert!(
            expr.contains("package(=goodfetch-protocol) & (kind(lib) | kind(bin))"),
            "missing goodfetch-protocol unit proptests: {expr}"
        );
        assert!(
            expr.contains("naming::tests::a_camel_case_name_reads_back_as_its_words$"),
            "missing naming proptest: {expr}"
        );
        assert!(
            expr.contains("package(=goodfetch-crawl) & (kind(lib) | kind(bin))"),
            "missing goodfetch-crawl prop_state_machine tests: {expr}"
        );
        // Representative `tests/it/` proptest suites.
        assert!(
            expr.contains("binary_id(=goodfetch-identity-profile::it)"),
            "missing drawing IT proptest: {expr}"
        );
        assert!(
            expr.contains("binary_id(=goodfetch-extractor::it)"),
            "missing microdata_budget IT proptest: {expr}"
        );
        assert!(
            expr.contains("binary_id(=goodfetch-collie::it)"),
            "missing invalid_calls IT proptest: {expr}"
        );
        // Simulation tests run separately under `--cfg tokio_unstable` and must be excluded.
        assert!(
            !expr.contains("simulation::"),
            "proptest filter must not include simulation:: tests: {expr}"
        );
        // Non-proptest unit tests in crates with proptests must be excluded (not whole-crate).
        assert!(
            !expr.contains("package(=goodfetch-engine) & (kind(lib) | kind(bin)) & all()"),
            "filter must not select entire crate: {expr}"
        );
    }
}
