//! Cost-tier classification completeness check for `tests/it/` integration
//! binaries (spec `#4187`, `#4207`).
//!
//! Every top-level `mod <name>;` declared in a workspace crate's
//! `tests/it/main.rs` must belong to exactly one of the four declarative cost
//! tier profiles in `.config/nextest.toml` (`hermetic`, `browser`, `container`,
//! `heavy`), and the three suite profiles (`t2`, `smoke`, `t3`) must be present.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use toml::{Table, Value};

use crate::check::Finding;
use crate::metadata;

/// Path to nextest's repository configuration, relative to the workspace root.
const NEXTEST_CONFIG: &str = ".config/nextest.toml";

/// Declarative cost/dependency tier for `tests/it/` integration modules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub(crate) enum CostTier {
    /// Fast in-process or local-loopback integration tests without real
    /// browsers, containers, or heavy builds/soaks.
    Hermetic,
    /// Integration tests launching real Chrome for Testing / Chromium.
    Browser,
    /// Integration tests requiring Docker/Podman containers, external database
    /// or vault emulators, or Toxiproxy.
    Container,
    /// Heavy suites: `compile_fail` (trybuild), `soak`, `at_scale`, `lazyfs`,
    /// `service_manager`, `source_build`, `tc_netem`, `simulation`, `online`,
    /// `cargo_consumer`, and `xtask` fixture-building tests.
    Heavy,
}

impl CostTier {
    pub(crate) const ALL: [Self; 4] = [Self::Hermetic, Self::Browser, Self::Container, Self::Heavy];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Hermetic => "hermetic",
            Self::Browser => "browser",
            Self::Container => "container",
            Self::Heavy => "heavy",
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
/// and three suite profiles, and classifies every module of every workspace
/// `tests/it/main.rs` binary into exactly one cost tier with zero overlap and
/// zero unknown entries.
pub(crate) fn check(root: &Path, cargo: &OsStr) -> Result<Vec<Finding>> {
    let config_path = root.join(NEXTEST_CONFIG);
    let nextest_toml = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let workspace_modules = discover_workspace_it_modules(root, cargo)?;
    let smoke_ids = discover_smoke_journey_ids(root)?;
    check_workspace_with_smoke(&nextest_toml, &workspace_modules, smoke_ids.as_ref())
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
    for tier in CostTier::ALL {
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
}
