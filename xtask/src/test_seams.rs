//! The governed test-seam and `ScriptedBrowsers` freeze lint (spec `#4190`,
//! `#4223` / `#4225`): reads the governed allowlist and optional shrinking
//! transitional freeze list from `docs/testing/dependencies-in-tests.md` and
//! verifies that:
//!
//! 1. Every `pub` / `pub(...)` `fn *_for_test` in production crates under
//!    `crates/` (excluding test-only crates and test files) is listed in the
//!    governed allowlist table; no unlisted test-only seam can sneak in.
//! 2. Every file referencing `ScriptedBrowsers`, `Launcher::scripted`, or
//!    `Launcher::Scripted` under `crates/` is in the transitional freeze list
//!    (which shrinks to empty and is removed in `#4225`, enforcing zero
//!    remaining `ScriptedBrowsers` usage across the workspace).
//! 3. Every allowlisted or transitional entry still exists in source (ratchet:
//!    migrated files must be removed from the transitional list immediately).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};
use syn::{ImplItemFn, ItemFn, Visibility};

use crate::check::Finding;
use crate::tree;

/// Canonical source of truth for governed test seams and transitional freeze entries.
const GUIDE: &str = "docs/testing/dependencies-in-tests.md";

/// Heading introducing the governed test-seam allowlist table.
const ALLOWLIST_HEADING: &str = "### Governed test-seam allowlist";

/// Heading introducing the shrinking transitional `ScriptedBrowsers` freeze list.
const FREEZE_HEADING: &str = "### Transitional ScriptedBrowsers freeze list";

/// Uncertified scripted-browser tokens forbidden outside the transitional freeze list.
const SCRIPTED_TOKENS: [&str; 3] = [
    "ScriptedBrowsers",
    "Launcher::scripted",
    "Launcher::Scripted",
];

/// Test-only crates and non-production subdirectories skipped when scanning for
/// production `*_for_test` seams.
const NON_PRODUCT_PATHS: [&str; 12] = [
    "/tests/",
    "/benches/",
    "/examples/",
    "/fuzz/",
    "crates/goodfetch-test-support/",
    "crates/goodfetch-test-client/",
    "crates/goodfetch-conformance/",
    "crates/goodfetch-stub-gateway/",
    "crates/goodfetch-simulation/",
    "crates/goodfetch-scripted-model/",
    "crates/goodfetch-recording-gate/",
    "crates/goodfetch-memory-site/",
];

#[derive(Debug, Default)]
struct Policy {
    /// `(path, seam_name)` pairs for `*_for_test` seams in production crates.
    for_test_seams: BTreeSet<(String, String)>,
    /// `(path, symbol_name)` pairs for non-`*_for_test` governed stand-ins (e.g. `CertifiedFakeCdp`).
    stand_ins: BTreeSet<(String, String)>,
    /// Files temporarily permitted to reference `ScriptedBrowsers` / `Launcher::scripted`.
    transitional_scripted: BTreeSet<String>,
}

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let guide_path = root.join(GUIDE);
    let guide_text =
        std::fs::read_to_string(&guide_path).with_context(|| format!("reading {GUIDE}"))?;
    let policy = parse_policy(&guide_text);
    let mut findings = Vec::new();

    if policy.stand_ins.is_empty() && policy.for_test_seams.is_empty() {
        findings.push(Finding::new(
            "missing-test-seam-allowlist",
            GUIDE,
            format!("{GUIDE} must contain `{ALLOWLIST_HEADING}` with at least one governed entry"),
        ));
    }

    // 1. Verify governed non-`*_for_test` stand-ins exist and define their symbol.
    for (path, symbol) in &policy.stand_ins {
        let full = root.join(path);
        match std::fs::read_to_string(&full) {
            Ok(source) if source.contains(symbol.as_str()) => {}
            Ok(_) => findings.push(Finding::new(
                "stale-test-seam",
                format!("{path}#{symbol}"),
                format!("{GUIDE} lists `{symbol}` in `{path}`, but the symbol is absent"),
            )),
            Err(_) => findings.push(Finding::new(
                "stale-test-seam",
                format!("{path}#{symbol}"),
                format!("{GUIDE} lists `{symbol}` in `{path}`, but the file does not exist"),
            )),
        }
    }

    // 2. Scan `crates/` for production `*_for_test` seams and `ScriptedBrowsers` usage.
    let mut found_for_test: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut found_scripted: BTreeSet<String> = BTreeSet::new();
    for path in tree::files(root, "crates")? {
        if Path::new(&path).extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let source =
            std::fs::read_to_string(root.join(&path)).with_context(|| format!("reading {path}"))?;

        if has_scripted_usage(&source) {
            found_scripted.insert(path.clone());
        }

        if is_production_rust(&path) {
            for (name, line) in find_pub_for_test_fns(&source) {
                found_for_test.insert((path.clone(), name), line);
            }
        }
    }

    // Check `*_for_test` seams against allowlist.
    for ((path, name), line) in &found_for_test {
        if !policy
            .for_test_seams
            .contains(&(path.clone(), name.clone()))
        {
            findings.push(Finding::new(
                "unlisted-test-seam",
                format!("{path}:{line}"),
                format!(
                    "production test-only seam `{name}` is not registered in {GUIDE}'s governed allowlist"
                ),
            ));
        }
    }
    for (path, name) in &policy.for_test_seams {
        if !found_for_test.contains_key(&(path.clone(), name.clone())) {
            findings.push(Finding::new(
                "stale-test-seam",
                format!("{path}#{name}"),
                format!(
                    "{GUIDE} lists `{name}` in `{path}`, but no such public `*_for_test` function exists: remove its entry"
                ),
            ));
        }
    }

    // Check `ScriptedBrowsers` / `Launcher::scripted` against transitional freeze list.
    for path in &found_scripted {
        if !policy.transitional_scripted.contains(path) {
            findings.push(Finding::new(
                "frozen-scripted-browsers",
                path,
                "uncertified `ScriptedBrowsers` / `Launcher::scripted` usage is frozen (spec #4190); use pinned Chrome for Testing or `CertifiedFakeCdp` instead",
            ));
        }
    }
    for path in &policy.transitional_scripted {
        if !found_scripted.contains(path) {
            findings.push(Finding::new(
                "stale-scripted-browsers-entry",
                path,
                format!(
                    "{GUIDE} lists `{path}` in the transitional freeze list, but it no longer uses `ScriptedBrowsers`: remove it to lock in the migration"
                ),
            ));
        }
    }

    Ok(findings)
}

fn parse_policy(markdown: &str) -> Policy {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Other,
        Allowlist,
        Freeze,
    }

    let mut policy = Policy::default();
    let mut section = Section::Other;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("### ") {
            section = if trimmed == ALLOWLIST_HEADING {
                Section::Allowlist
            } else if trimmed == FREEZE_HEADING {
                Section::Freeze
            } else {
                Section::Other
            };
            continue;
        }
        match section {
            Section::Allowlist if trimmed.starts_with('|') => {
                let cells: Vec<&str> = trimmed
                    .trim_matches('|')
                    .split('|')
                    .map(str::trim)
                    .collect();
                if cells.len() < 2 || cells[0] == "Seam" || cells[0].starts_with("---") {
                    continue;
                }
                let Some(seam) = strip_backticks(cells[0]) else {
                    continue;
                };
                let Some(path) = strip_backticks(cells[1]) else {
                    continue;
                };
                if seam.ends_with("_for_test") {
                    policy
                        .for_test_seams
                        .insert((path.to_owned(), seam.to_owned()));
                } else {
                    policy.stand_ins.insert((path.to_owned(), seam.to_owned()));
                }
            }
            Section::Freeze if trimmed.starts_with("- ") => {
                if let Some(path) = strip_backticks(trimmed.trim_start_matches("- ").trim()) {
                    policy.transitional_scripted.insert(path.to_owned());
                }
            }
            _ => {}
        }
    }
    policy
}

fn strip_backticks(cell: &str) -> Option<&str> {
    let trimmed = cell.trim();
    let inner = trimmed.strip_prefix('`')?.strip_suffix('`')?;
    (!inner.is_empty()).then_some(inner)
}

fn is_production_rust(path: &str) -> bool {
    !path.ends_with("tests.rs")
        && !path.ends_with("/build.rs")
        && !NON_PRODUCT_PATHS.iter().any(|part| path.contains(part))
}

fn has_scripted_usage(source: &str) -> bool {
    source.lines().any(|line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            return false;
        }
        let code = trimmed.split("//").next().unwrap_or(trimmed);
        SCRIPTED_TOKENS.iter().any(|token| code.contains(*token))
    })
}

fn find_pub_for_test_fns(source: &str) -> Vec<(String, usize)> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut finder = ForTestFinder { found: Vec::new() };
    finder.visit_file(&file);
    finder.found
}

struct ForTestFinder {
    found: Vec<(String, usize)>,
}

impl ForTestFinder {
    fn record_if_public_for_test(&mut self, vis: &Visibility, ident: &syn::Ident) {
        if matches!(vis, Visibility::Inherited) {
            return;
        }
        let name = ident.to_string();
        if name.ends_with("_for_test") {
            let line = ident.span().start().line;
            self.found.push((name, line));
        }
    }
}

impl<'ast> Visit<'ast> for ForTestFinder {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        self.record_if_public_for_test(&item.vis, &item.sig.ident);
        visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        self.record_if_public_for_test(&item.vis, &item.sig.ident);
        visit::visit_impl_item_fn(self, item);
    }
}
