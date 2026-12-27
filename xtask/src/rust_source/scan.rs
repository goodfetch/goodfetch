//! Shared production-Rust file scanning and `#[cfg(test)]`-skipping visitor
//! boilerplate for `xtask` AST invariant checks.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

use anyhow::{Context as _, Result};

use super::{OutOfLineTestMods, is_production_rust};
use crate::tree;

/// Walks `scan_roots` under `root`, parses production `.rs` files while
/// collecting out-of-line `#[cfg(test)]` modules, and returns only non-test
/// production files whose raw source satisfies `include_source`.
///
/// Files that do not satisfy `include_source` and do not mention `mod` are
/// skipped before `syn::parse_file` for speed.
pub(crate) fn parse_production_files(
    root: &Path,
    scan_roots: &[&str],
    include_source: impl Fn(&str) -> bool,
) -> Result<Vec<(String, syn::File)>> {
    let mut parsed = Vec::new();
    let mut out_of_line_tests = OutOfLineTestMods::default();

    for &scan_root in scan_roots {
        if !root.join(scan_root).is_dir() {
            continue;
        }
        for path in tree::files(root, scan_root)? {
            if !is_production_rust(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            let keep = include_source(&source);
            if !keep && !source.contains("mod ") {
                continue;
            }
            let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
            out_of_line_tests.collect(&path, &file);
            if keep {
                parsed.push((path, file));
            }
        }
    }

    parsed.retain(|(path, _)| !out_of_line_tests.contains(path));
    Ok(parsed)
}

/// Generates `syn::visit::Visit` methods that skip `#[cfg(test)]`-gated AST
/// nodes before delegating to `syn::visit`.
///
/// - `items` generates `visit_item`, `visit_impl_item`, and `visit_trait_item`.
/// - `full` additionally generates `visit_local`, `visit_stmt_macro`,
///   `visit_arm`, and `visit_expr`.
macro_rules! skip_cfg_test_visit_methods {
    (items) => {
        fn visit_item(&mut self, item: &'ast syn::Item) {
            if crate::rust_source::has_cfg_test(crate::rust_source::item_attributes(item)) {
                return;
            }
            syn::visit::visit_item(self, item);
        }

        fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
            if crate::rust_source::has_cfg_test(crate::rust_source::impl_item_attributes(item)) {
                return;
            }
            syn::visit::visit_impl_item(self, item);
        }

        fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
            if crate::rust_source::has_cfg_test(crate::rust_source::trait_item_attributes(item)) {
                return;
            }
            syn::visit::visit_trait_item(self, item);
        }
    };
    (full) => {
        crate::rust_source::skip_cfg_test_visit_methods!(items);

        fn visit_local(&mut self, local: &'ast syn::Local) {
            if crate::rust_source::has_cfg_test(&local.attrs) {
                return;
            }
            syn::visit::visit_local(self, local);
        }

        fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
            if crate::rust_source::has_cfg_test(&mac.attrs) {
                return;
            }
            syn::visit::visit_stmt_macro(self, mac);
        }

        fn visit_arm(&mut self, arm: &'ast syn::Arm) {
            if crate::rust_source::has_cfg_test(&arm.attrs) {
                return;
            }
            syn::visit::visit_arm(self, arm);
        }

        fn visit_expr(&mut self, expr: &'ast syn::Expr) {
            if crate::rust_source::has_cfg_test(crate::rust_source::expr_attributes(expr)) {
                return;
            }
            syn::visit::visit_expr(self, expr);
        }
    };
}

pub(crate) use skip_cfg_test_visit_methods;
