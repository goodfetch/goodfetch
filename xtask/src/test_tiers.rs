//! Cost-tier classification completeness check for Rust `tests/it/` integration
//! binaries and non-unit Vitest suites (spec `#4187`, `#4207`; spec `#4339` / N6).
//!
//! Every top-level `mod <name>;` declared in a workspace crate's
//! `tests/it/main.rs` must belong to exactly one of the four declarative cost
//! tier profiles in `.config/nextest.toml` (`hermetic`, `browser`, `container`,
//! `heavy`), the three suite profiles (`t2`, `smoke`, `t3`) must be present,
//! and every non-unit Vitest test across the workspace must carry exactly one
//! canonical cost tag (`hermetic`, `browser`, `container`, `registry`)
//! registered under `strictTags: true` in `vitest.config.ts`.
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

/// Path to nextest's repository configuration, relative to the workspace root.
const NEXTEST_CONFIG: &str = ".config/nextest.toml";

/// Path to Vitest's root configuration, relative to the workspace root.
const VITEST_CONFIG: &str = "vitest.config.ts";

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
/// and three suite profiles, classifies every module of every workspace
/// `tests/it/main.rs` binary into exactly one cost tier with zero overlap and
/// zero unknown entries, and verifies that every non-unit Vitest test carries
/// exactly one canonical cost tag (`hermetic`, `browser`, `container`,
/// `registry`) under `strictTags: true`.
pub(crate) fn check(root: &Path, cargo: &OsStr) -> Result<Vec<Finding>> {
    let config_path = root.join(NEXTEST_CONFIG);
    let nextest_toml = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let workspace_modules = discover_workspace_it_modules(root, cargo)?;
    let smoke_ids = discover_smoke_journey_ids(root)?;
    let mut findings =
        check_workspace_with_smoke(&nextest_toml, &workspace_modules, smoke_ids.as_ref())?;
    findings.extend(check_vitest_workspace(root)?);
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

    let vitest_bin = root.join("node_modules/.bin/vitest");
    if !vitest_bin.is_file() {
        findings.push(Finding::new(
            "vitest-unavailable",
            VITEST_CONFIG,
            "node_modules/.bin/vitest is missing; run `pnpm install` so `xtask test-tiers` can verify Vitest cost tags",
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

/// Discovers every workspace package with a `tests/it/main.rs` integration test
/// target and reads its declared top-level modules.
fn discover_workspace_it_modules(
    root: &Path,
    cargo: &OsStr,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let packages = metadata::packages(cargo, root)?;
    let mut map = BTreeMap::new();
    for package in packages {
        for target in package.targets {
            if !target.kind.iter().any(|kind| kind == "test") || target.name != "it" {
                continue;
            }
            let src = &target.src_path;
            let is_it_main = src.file_name().is_some_and(|name| name == "main.rs")
                && src
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|dir| dir == "it")
                && src
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .is_some_and(|dir| dir == "tests");
            if !is_it_main {
                continue;
            }
            let source = std::fs::read_to_string(src)
                .with_context(|| format!("reading {}", src.display()))?;
            let modules = parse_mod_declarations(&source);
            map.insert(package.name.clone(), modules);
        }
    }
    Ok(map)
}

/// Pure validation core comparing `.config/nextest.toml` against the workspace
/// `tests/it/main.rs` module inventory.
#[cfg(test)]
pub(crate) fn check_workspace(
    nextest_toml: &str,
    workspace_modules: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Vec<Finding>> {
    check_workspace_with_smoke(nextest_toml, workspace_modules, None)
}

/// Pure validation core comparing `.config/nextest.toml` against the workspace
/// `tests/it/main.rs` module inventory, `[profile.t2]`/`[profile.hermetic]`
/// parity, and optional `[profile.smoke]` Journey ID parity.
pub(crate) fn check_workspace_with_smoke(
    nextest_toml: &str,
    workspace_modules: &BTreeMap<String, BTreeSet<String>>,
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
    for suite in REQUIRED_SUITE_PROFILES {
        if profile_default_filter(profiles, suite).is_none() {
            findings.push(Finding::new(
                "missing-suite-profile",
                format!("{NEXTEST_CONFIG}#profile.{suite}"),
                format!("profile `{suite}` must define `default-filter` in {NEXTEST_CONFIG}"),
            ));
        }
    }

    let mut assigned: BTreeMap<(String, String), CostTier> = BTreeMap::new();
    let mut hermetic_raw: BTreeSet<(String, String)> = BTreeSet::new();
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
        for (pkg, modules) in parsed {
            for module in modules {
                let key = (pkg.clone(), module.clone());
                if tier == CostTier::Hermetic {
                    hermetic_raw.insert(key.clone());
                }
                if let Some(previous) = assigned.insert(key, tier) {
                    findings.push(Finding::new(
                        "overlapping-it-module",
                        format!("{pkg}::it::{module}"),
                        format!(
                            "classified in both `{}` and `{}`; each tests/it/ module must belong to exactly one cost tier",
                            previous.name(),
                            tier.name()
                        ),
                    ));
                }
                let known = workspace_modules
                    .get(&pkg)
                    .is_some_and(|mods| mods.contains(&module));
                if !known {
                    findings.push(Finding::new(
                        "unknown-it-module",
                        format!("{pkg}::it::{module}"),
                        format!(
                            "listed in profile `{}` but no `mod {module};` exists in {pkg}'s tests/it/main.rs",
                            tier.name()
                        ),
                    ));
                }
            }
        }
    }

    for (pkg, modules) in workspace_modules {
        for module in modules {
            if !assigned.contains_key(&(pkg.clone(), module.clone())) {
                findings.push(Finding::new(
                    "unclassified-it-module",
                    format!("{pkg}::it::{module}"),
                    format!(
                        "no cost tier profile (hermetic, browser, container, heavy) in {NEXTEST_CONFIG} classifies `{pkg}::it::{module}`"
                    ),
                ));
            }
        }
    }

    check_t2_hermetic_parity(profiles, &hermetic_raw, &mut findings);
    if let Some(expected_smoke) = smoke_journey_ids {
        check_smoke_profile_parity(profiles, expected_smoke, &mut findings);
    }

    Ok(findings)
}

/// Verifies that `[profile.t2]`'s `tests/it/` modules match `[profile.hermetic]`
/// exactly so adding or reclassifying a hermetic module cannot drift out of T2.
fn check_t2_hermetic_parity(
    profiles: &Table,
    hermetic_set: &BTreeSet<(String, String)>,
    findings: &mut Vec<Finding>,
) {
    let Some(t2_filter) = profile_default_filter(profiles, "t2") else {
        return;
    };
    let stripped = t2_filter
        .find("(binary_id(")
        .map_or(t2_filter, |idx| &t2_filter[idx..]);
    let parsed_t2 = match parse_tier_filter(stripped) {
        Ok(parsed) => parsed,
        Err(error) => {
            findings.push(Finding::new(
                "t2-hermetic-drift",
                format!("{NEXTEST_CONFIG}#profile.t2"),
                format!("could not parse [profile.t2] tests/it/ terms: {error:#}"),
            ));
            return;
        }
    };
    let t2_set: BTreeSet<(String, String)> = parsed_t2
        .into_iter()
        .flat_map(|(pkg, mods)| mods.into_iter().map(move |m| (pkg.clone(), m)))
        .collect();
    for (pkg, module) in hermetic_set.difference(&t2_set) {
        findings.push(Finding::new(
            "t2-hermetic-drift",
            format!("{pkg}::it::{module}"),
            format!(
                "classified in [profile.hermetic] but missing from [profile.t2] in {NEXTEST_CONFIG}"
            ),
        ));
    }
    for (pkg, module) in t2_set.difference(hermetic_set) {
        findings.push(Finding::new(
            "t2-hermetic-drift",
            format!("{pkg}::it::{module}"),
            format!(
                "listed in [profile.t2] but not classified in [profile.hermetic] in {NEXTEST_CONFIG}"
            ),
        ));
    }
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

/// Extracts every top-level `mod <ident>;` declaration from a `tests/it/main.rs`
/// source file, ignoring line/block comments.
pub(crate) fn parse_mod_declarations(source: &str) -> BTreeSet<String> {
    let mut modules = BTreeSet::new();
    let mut in_block_comment = false;
    let mut brace_depth: usize = 0;
    for raw_line in source.lines() {
        let mut line = raw_line;
        let mut cleaned = String::new();
        while !line.is_empty() {
            if in_block_comment {
                if let Some(end) = line.find("*/") {
                    in_block_comment = false;
                    line = &line[end + 2..];
                } else {
                    break;
                }
            } else if let Some(start) = line.find("/*") {
                if let Some(line_comment) = line.find("//")
                    && line_comment < start
                {
                    cleaned.push_str(&line[..line_comment]);
                    break;
                }
                cleaned.push_str(&line[..start]);
                in_block_comment = true;
                line = &line[start + 2..];
            } else if let Some(line_comment) = line.find("//") {
                cleaned.push_str(&line[..line_comment]);
                break;
            } else {
                cleaned.push_str(line);
                break;
            }
        }
        let line_depth = brace_depth;
        for ch in cleaned.chars() {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
        }
        if line_depth != 0 {
            continue;
        }
        let trimmed = cleaned.trim();
        let rest = strip_visibility(trimmed);
        if let Some(after_mod) = rest.strip_prefix("mod ") {
            let after_mod = after_mod.trim();
            if let Some(name) = after_mod.strip_suffix(';') {
                let name = name.trim();
                if is_ident(name) {
                    modules.insert(name.to_owned());
                }
            }
        }
    }
    modules
}

fn strip_visibility(line: &str) -> &str {
    if let Some(after_pub) = line.strip_prefix("pub") {
        let after_pub = after_pub.trim_start();
        if let Some(after_paren) = after_pub.strip_prefix('(')
            && let Some(close) = after_paren.find(')')
        {
            return after_paren[close + 1..].trim_start();
        }
        if line.starts_with("pub ") || line.starts_with("pub\t") {
            return after_pub;
        }
    }
    line
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Parses a structured cost-tier nextest filterset of the form:
/// `(binary_id(<pkg>::it) & test(/^(mod1|mod2|...)::/)) | ...`
/// or `none()`.
pub(crate) fn parse_tier_filter(expr: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let trimmed = expr.trim();
    if trimmed == "none()" {
        return Ok(BTreeMap::new());
    }
    let mut result: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for raw_clause in split_top_level_or(trimmed)? {
        let clause = raw_clause.trim();
        let inner = clause
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .with_context(|| {
                format!("expected parenthesized clause `(binary_id(<pkg>::it) & test(...))`, got `{clause}`")
            })?
            .trim();
        let (lhs, rhs) = inner.split_once('&').with_context(|| {
            format!("expected `binary_id(<pkg>::it) & test(...)`, got `{inner}`")
        })?;
        let pkg = parse_binary_id(lhs.trim())?;
        let mods = parse_module_regex(rhs.trim())?;
        result.entry(pkg).or_default().extend(mods);
    }
    Ok(result)
}

fn split_top_level_or(expr: &str) -> Result<Vec<&str>> {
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
            b'|' if !in_regex && depth == 0 => {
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
        .with_context(|| format!("expected `binary_id(<pkg>::it)`, got `{part}`"))?
        .trim();
    let pkg = inner
        .strip_suffix("::it")
        .with_context(|| format!("expected `<pkg>::it` binary_id, got `{inner}`"))?;
    if pkg.is_empty() {
        bail!("empty package name in `{part}`");
    }
    Ok(pkg.to_owned())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_modules() -> BTreeMap<String, BTreeSet<String>> {
        BTreeMap::from([
            (
                "crate-a".to_owned(),
                BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]),
            ),
            (
                "crate-b".to_owned(),
                BTreeSet::from(["chrome".to_owned(), "pg".to_owned(), "soak".to_owned()]),
            ),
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
        modules
            .get_mut("crate-a")
            .unwrap()
            .insert("untagged_new_mod".to_owned());
        let findings = check_workspace(valid_nextest_toml(), &modules).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "unclassified-it-module");
        assert_eq!(findings[0].subject, "crate-a::it::untagged_new_mod");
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
        let src = "
// mod commented_out;
/* mod block_commented; */
mod alpha;
pub mod beta;
#[cfg(tokio_unstable)]
pub(crate) mod gamma;
mod inline {
    mod nested;
}
";
        let mods = parse_mod_declarations(src);
        assert_eq!(
            mods,
            BTreeSet::from(["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()])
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
}
