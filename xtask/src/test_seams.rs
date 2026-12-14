//! The governed test-seam and retired `ScriptedBrowsers` lint (spec `#4190`,
//! `#4223` / `#4225`): reads the governed allowlist from `ci/test-seams.toml`
//! and verifies that:
//!
//! 1. Every production (non-`#[cfg(test)]`) `pub` / `pub(...)` `fn *_for_test`
//!    under `crates/` (excluding test-only crates, test files, and out-of-line
//!    `#[cfg(test)]` modules via [`crate::rust_source`]) is listed in
//!    `ci/test-seams.toml`; no unlisted test-only seam can sneak into release
//!    builds.
//! 2. Zero files under `crates/` reference retired `ScriptedBrowsers`,
//!    `Launcher::scripted`, or `Launcher::Scripted`, and the retired
//!    transitional freeze list cannot be reintroduced into
//!    `docs/testing/dependencies-in-tests.md`.
//! 3. Every allowlisted entry still exists in source with its declared kind
//!    (ratchet: removed seams must be removed from `ci/test-seams.toml`
//!    immediately, and `cfg-test-seam` entries must stay `#[cfg(test)]`-gated).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr as _;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use syn::visit::{self, Visit};
use syn::{ImplItemFn, ItemFn, ItemImpl, ItemTrait, TraitItem, TraitItemFn, Visibility};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust, item_attributes,
};
use crate::tree;

/// Canonical TOML manifest for governed test seams and certified stand-ins.
const MANIFEST: &str = "ci/test-seams.toml";

/// Testing guide checked to prevent reintroduction of the retired freeze list.
const GUIDE: &str = "docs/testing/dependencies-in-tests.md";

/// Retired heading that must not return once `ScriptedBrowsers` is deleted.
const RETIRED_FREEZE_HEADING: &str = "### Transitional ScriptedBrowsers freeze list";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    seam: Vec<SeamEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SeamKind {
    CertifiedStandIn,
    ProductionSeam,
    CfgTestSeam,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeamEntry {
    seam: String,
    file: String,
    kind: SeamKind,
    rationale: String,
}

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let manifest_path = root.join(MANIFEST);
    let manifest_text =
        std::fs::read_to_string(&manifest_path).with_context(|| format!("reading {MANIFEST}"))?;
    let manifest: Manifest =
        toml::from_str(&manifest_text).with_context(|| format!("parsing {MANIFEST}"))?;
    let mut findings = Vec::new();

    if manifest.seam.is_empty() {
        findings.push(Finding::new(
            "missing-test-seam-allowlist",
            MANIFEST,
            format!("{MANIFEST} must contain at least one `[[seam]]` entry"),
        ));
    }

    check_retired_guide_heading(root, &mut findings)?;

    let mut allowed_prod_for_test: BTreeSet<(String, String)> = BTreeSet::new();
    let mut symbol_entries: Vec<&SeamEntry> = Vec::new();
    let mut cfg_test_entries: Vec<&SeamEntry> = Vec::new();
    for entry in &manifest.seam {
        if entry.rationale.trim().is_empty() {
            findings.push(Finding::new(
                "unexplained-test-seam",
                format!("{}#{}", entry.file, entry.seam),
                format!("{MANIFEST} must explain why `{}` is permitted", entry.seam),
            ));
        }
        match entry.kind {
            SeamKind::ProductionSeam if entry.seam.ends_with("_for_test") => {
                allowed_prod_for_test.insert((entry.file.clone(), entry.seam.clone()));
            }
            SeamKind::CertifiedStandIn | SeamKind::ProductionSeam => {
                symbol_entries.push(entry);
            }
            SeamKind::CfgTestSeam => {
                cfg_test_entries.push(entry);
            }
        }
    }

    check_symbol_entries(root, &symbol_entries, &mut findings);
    let scan = scan_crates(root)?;
    check_cfg_test_entries(root, &cfg_test_entries, &scan.for_test, &mut findings);
    check_prod_for_test(&allowed_prod_for_test, &scan.for_test, &mut findings);

    // Enforce zero `ScriptedBrowsers` / `Launcher::scripted` / `Launcher::Scripted` usage workspace-wide.
    for path in &scan.scripted {
        findings.push(Finding::new(
            "forbidden-scripted-browsers",
            path,
            "uncertified `ScriptedBrowsers` / `Launcher::scripted` is retired (spec #4190 / #4225); use pinned Chrome for Testing or `CertifiedFakeCdp` instead",
        ));
    }

    Ok(findings)
}

struct CrateScan {
    for_test: BTreeMap<(String, String), usize>,
    scripted: BTreeSet<String>,
}

fn check_retired_guide_heading(root: &Path, findings: &mut Vec<Finding>) -> Result<()> {
    let guide_path = root.join(GUIDE);
    if !guide_path.is_file() {
        return Ok(());
    }
    let guide_text =
        std::fs::read_to_string(&guide_path).with_context(|| format!("reading {GUIDE}"))?;
    if guide_text
        .lines()
        .any(|line| line.trim() == RETIRED_FREEZE_HEADING)
    {
        findings.push(Finding::new(
            "retired-scripted-browsers-freeze-list",
            GUIDE,
            format!(
                "{GUIDE} still contains `{RETIRED_FREEZE_HEADING}`: `ScriptedBrowsers` is retired (spec #4190 / #4225) and no transitional freeze list is permitted"
            ),
        ));
    }
    Ok(())
}

/// Verify governed stand-ins and non-`*_for_test` production seams exist.
fn check_symbol_entries(root: &Path, entries: &[&SeamEntry], findings: &mut Vec<Finding>) {
    for entry in entries {
        let full = root.join(&entry.file);
        match std::fs::read_to_string(&full) {
            Ok(source) if source.contains(entry.seam.as_str()) => {}
            Ok(_) => findings.push(Finding::new(
                "stale-test-seam",
                format!("{}#{}", entry.file, entry.seam),
                format!(
                    "{MANIFEST} lists `{}` in `{}`, but the symbol is absent",
                    entry.seam, entry.file
                ),
            )),
            Err(_) => findings.push(Finding::new(
                "stale-test-seam",
                format!("{}#{}", entry.file, entry.seam),
                format!(
                    "{MANIFEST} lists `{}` in `{}`, but the file does not exist",
                    entry.seam, entry.file
                ),
            )),
        }
    }
}

/// Scan `crates/` for production `*_for_test` seams and `ScriptedBrowsers` usage.
fn scan_crates(root: &Path) -> Result<CrateScan> {
    let mut parsed_prod: Vec<(String, syn::File)> = Vec::new();
    let mut out_of_line_tests = OutOfLineTestMods::default();
    let mut scripted: BTreeSet<String> = BTreeSet::new();
    for path in tree::files(root, "crates")? {
        if Path::new(&path).extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let source =
            std::fs::read_to_string(root.join(&path)).with_context(|| format!("reading {path}"))?;

        if has_scripted_usage(&source).with_context(|| format!("lexing {path}"))? {
            scripted.insert(path.clone());
        }

        if is_production_rust(&path) {
            let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
            out_of_line_tests.collect(&path, &file);
            parsed_prod.push((path, file));
        }
    }

    let mut for_test: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (path, file) in &parsed_prod {
        if out_of_line_tests.contains(path) {
            continue;
        }
        let mut finder = ForTestFinder { found: Vec::new() };
        finder.visit_file(file);
        for (name, line) in finder.found {
            for_test.insert((path.clone(), name), line);
        }
    }
    Ok(CrateScan { for_test, scripted })
}

/// Check `#[cfg(test)]` seams listed in the manifest still exist and stay gated.
fn check_cfg_test_entries(
    root: &Path,
    entries: &[&SeamEntry],
    found_for_test: &BTreeMap<(String, String), usize>,
    findings: &mut Vec<Finding>,
) {
    for entry in entries {
        if found_for_test.contains_key(&(entry.file.clone(), entry.seam.clone())) {
            // Unguarded production seam: reported below as `unlisted-test-seam`.
            continue;
        }
        let full = root.join(&entry.file);
        match std::fs::read_to_string(&full) {
            Ok(source) => {
                let exists =
                    syn::parse_file(&source).is_ok_and(|file| has_cfg_test_fn(&file, &entry.seam));
                if !exists {
                    findings.push(Finding::new(
                        "stale-test-seam",
                        format!("{}#{}", entry.file, entry.seam),
                        format!(
                            "{MANIFEST} lists `#[cfg(test)]` seam `{}` in `{}`, but no such function exists: remove its entry",
                            entry.seam, entry.file
                        ),
                    ));
                }
            }
            Err(_) => findings.push(Finding::new(
                "stale-test-seam",
                format!("{}#{}", entry.file, entry.seam),
                format!(
                    "{MANIFEST} lists `{}` in `{}`, but the file does not exist",
                    entry.seam, entry.file
                ),
            )),
        }
    }
}

/// Check production `*_for_test` seams against the allowlist.
fn check_prod_for_test(
    allowed_prod_for_test: &BTreeSet<(String, String)>,
    found_for_test: &BTreeMap<(String, String), usize>,
    findings: &mut Vec<Finding>,
) {
    for ((path, name), line) in found_for_test {
        if !allowed_prod_for_test.contains(&(path.clone(), name.clone())) {
            findings.push(Finding::new(
                "unlisted-test-seam",
                format!("{path}:{line}"),
                format!(
                    "production test-only seam `{name}` is not registered in {MANIFEST}'s governed allowlist"
                ),
            ));
        }
    }
    for (path, name) in allowed_prod_for_test {
        if !found_for_test.contains_key(&(path.clone(), name.clone())) {
            findings.push(Finding::new(
                "stale-test-seam",
                format!("{path}#{name}"),
                format!(
                    "{MANIFEST} lists `{name}` in `{path}`, but no such public production `*_for_test` function exists: remove its entry"
                ),
            ));
        }
    }
}

fn has_scripted_usage(source: &str) -> Result<bool> {
    let tokens =
        proc_macro2::TokenStream::from_str(source).map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(token_stream_has_scripted(tokens))
}

fn token_stream_has_scripted(tokens: proc_macro2::TokenStream) -> bool {
    let trees: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
    for (idx, tree) in trees.iter().enumerate() {
        match tree {
            proc_macro2::TokenTree::Group(group) => {
                if token_stream_has_scripted(group.stream()) {
                    return true;
                }
            }
            proc_macro2::TokenTree::Ident(ident) => {
                if ident == "ScriptedBrowsers" {
                    return true;
                }
                if ident == "Launcher"
                    && matches!(
                        trees.get(idx + 1),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                    )
                    && matches!(
                        trees.get(idx + 2),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                    )
                    && matches!(
                        trees.get(idx + 3),
                        Some(proc_macro2::TokenTree::Ident(next))
                            if next == "scripted" || next == "Scripted"
                    )
                {
                    return true;
                }
            }
            proc_macro2::TokenTree::Punct(_) | proc_macro2::TokenTree::Literal(_) => {}
        }
    }
    false
}

fn trait_item_attributes(item: &TraitItem) -> &[syn::Attribute] {
    match item {
        TraitItem::Const(item) => &item.attrs,
        TraitItem::Fn(item) => &item.attrs,
        TraitItem::Type(item) => &item.attrs,
        TraitItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

struct ForTestFinder {
    found: Vec<(String, usize)>,
}

impl ForTestFinder {
    fn record_for_test(&mut self, ident: &syn::Ident) {
        let name = ident.to_string();
        if name.ends_with("_for_test") {
            let line = ident.span().start().line;
            self.found.push((name, line));
        }
    }

    fn record_if_public_for_test(&mut self, vis: &Visibility, ident: &syn::Ident) {
        if matches!(vis, Visibility::Inherited) {
            return;
        }
        self.record_for_test(ident);
    }
}

impl<'ast> Visit<'ast> for ForTestFinder {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test(&file.attrs) {
            return;
        }
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if has_cfg_test(item_attributes(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if has_cfg_test(impl_item_attributes(item)) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        if has_cfg_test(trait_item_attributes(item)) {
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_item_trait(&mut self, item: &'ast ItemTrait) {
        if !matches!(item.vis, Visibility::Inherited) {
            for trait_item in &item.items {
                if !has_cfg_test(trait_item_attributes(trait_item))
                    && let TraitItem::Fn(func) = trait_item
                {
                    self.record_for_test(&func.sig.ident);
                }
            }
        }
        visit::visit_item_trait(self, item);
    }

    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        if item.trait_.is_some() {
            for impl_item in &item.items {
                if !has_cfg_test(impl_item_attributes(impl_item))
                    && let syn::ImplItem::Fn(func) = impl_item
                {
                    self.record_for_test(&func.sig.ident);
                }
            }
        }
        visit::visit_item_impl(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        self.record_if_public_for_test(&item.vis, &item.sig.ident);
        visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        self.record_if_public_for_test(&item.vis, &item.sig.ident);
        visit::visit_impl_item_fn(self, item);
    }
}

fn has_cfg_test_fn(file: &syn::File, target: &str) -> bool {
    struct CfgTestFnFinder<'a> {
        target: &'a str,
        in_cfg_test: bool,
        found: bool,
    }

    impl<'ast> Visit<'ast> for CfgTestFnFinder<'_> {
        fn visit_item(&mut self, item: &'ast syn::Item) {
            if self.found {
                return;
            }
            let prev = self.in_cfg_test;
            if has_cfg_test(item_attributes(item)) {
                self.in_cfg_test = true;
            }
            visit::visit_item(self, item);
            self.in_cfg_test = prev;
        }

        fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
            if self.found {
                return;
            }
            let prev = self.in_cfg_test;
            if has_cfg_test(impl_item_attributes(item)) {
                self.in_cfg_test = true;
            }
            visit::visit_impl_item(self, item);
            self.in_cfg_test = prev;
        }

        fn visit_trait_item(&mut self, item: &'ast TraitItem) {
            if self.found {
                return;
            }
            let prev = self.in_cfg_test;
            if has_cfg_test(trait_item_attributes(item)) {
                self.in_cfg_test = true;
            }
            visit::visit_trait_item(self, item);
            self.in_cfg_test = prev;
        }

        fn visit_item_fn(&mut self, item: &'ast ItemFn) {
            if self.in_cfg_test && item.sig.ident == self.target {
                self.found = true;
                return;
            }
            visit::visit_item_fn(self, item);
        }

        fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
            if self.in_cfg_test && item.sig.ident == self.target {
                self.found = true;
                return;
            }
            visit::visit_impl_item_fn(self, item);
        }

        fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
            if self.in_cfg_test && item.sig.ident == self.target {
                self.found = true;
                return;
            }
            visit::visit_trait_item_fn(self, item);
        }
    }

    let mut finder = CfgTestFnFinder {
        target,
        in_cfg_test: has_cfg_test(&file.attrs),
        found: false,
    };
    finder.visit_file(file);
    finder.found
}
